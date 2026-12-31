//! Meetings data lives in the single Database module. Capture runs on Desktop.
pub(crate) mod debrief;
pub(crate) mod discovery;
mod speakers;
pub mod transcription;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub use speakers::SpeakerRename;
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;
use vox_connections::{
    ACTIVITY_SCHEMA, ActivityChange, ConnectorFunction, Export, Field, FieldType,
    FunctionOperation, Manifest, ModelAccess, ModuleFunction, ModuleKind, ModuleSpec,
    ProjectedRecord, Record, RegisteredFunction, Resource, Result, Slot, SourceOrder, Storage,
    StorageAccess, StorageError, Update, Upsert,
};

use crate::{ScopedStorage, StorageHost, backend, column, stmt};

pub const MODULE: &str = "meetings";
pub(crate) const RESOURCE: &str = "records";
pub(crate) const ACTIVITY_EXPORT: &str = "activity";
const VERSION: i32 = 1;

pub struct ReadSummary;
pub struct ReadTranscript;

const fn read_descriptor(
    id: &'static str,
    label: &'static str,
    output: &'static str,
) -> ConnectorFunction {
    ConnectorFunction {
        id,
        label,
        icon: "file-text",
        purpose: "Read an explicitly shared meeting projection",
        operation: FunctionOperation::Read,
        resource: Some(RESOURCE),
        input_schema: "meetings.lookup.v1",
        output_schema: output,
        event_export: None,
        export_id: None,
        model_access: ModelAccess::SelectedAccount,
    }
}

impl ModuleFunction for ReadSummary {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = read_descriptor(
        "get_meeting_summary",
        "Get meeting summary",
        "meetings.summary.v1",
    );
}

impl ModuleFunction for ReadTranscript {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = read_descriptor(
        "get_meeting_transcript",
        "Get meeting transcript",
        "meetings.transcript.v1",
    );
}

pub struct EmitMeeting;
impl ModuleFunction for EmitMeeting {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "emit_meeting_event",
        label: "Publish meeting to Timeline",
        icon: "calendar",
        purpose: "Publish the meeting title, start, and recorded duration to linked Timeline.",
        operation: FunctionOperation::Emit,
        resource: Some(RESOURCE),
        input_schema: "vox.record_committed.v1",
        output_schema: "vox.record_change.v1",
        // This host's typed activity adapter is registered in module_links::delivery.
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}

pub(crate) fn project_activity(record: Record) -> Result<ActivityChange> {
    let parse = |field| {
        record
            .data
            .get(field)
            .and_then(Value::as_str)
            .ok_or(StorageError::Backend)
    };
    let listing: Listing =
        serde_json::from_str(parse("listing")?).map_err(|_| StorageError::Backend)?;
    let snapshot: Value =
        serde_json::from_str(parse("snapshot")?).map_err(|_| StorageError::Backend)?;
    let recorded_frames = recorded_frames(&snapshot);
    let mut data = vox_connections::Data::from_iter([
        ("title".into(), json!(listing.title)),
        ("occurred_at".into(), json!(parse("created")?)),
        ("meeting_id".into(), json!(listing.id)),
    ]);
    if recorded_frames > 0 {
        data.insert(
            "duration_seconds".into(),
            json!(recorded_frames.div_ceil(16_000).min(7_200)),
        );
    }
    Ok(ActivityChange::Upsert(ProjectedRecord {
        receipt: record.receipt,
        data,
    }))
}

pub struct RecordedTime;
impl ModuleFunction for RecordedTime {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "recorded_time",
        label: "Recorded time",
        icon: "panels-top-left",
        purpose: "Total recorded time for Home",
        operation: FunctionOperation::Read,
        resource: Some(RESOURCE),
        input_schema: "home.day.v1",
        output_schema: "meetings.seconds.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
static FUNCTIONS: [RegisteredFunction; 7] = [
    RegisteredFunction::new(&discovery::Search),
    RegisteredFunction::new(&ReadSummary),
    RegisteredFunction::new(&ReadTranscript),
    RegisteredFunction::new(&transcription::TranscribeTrack),
    RegisteredFunction::new(&transcription::TranslateTranscript),
    RegisteredFunction::new(&EmitMeeting),
    RegisteredFunction::new(&RecordedTime),
];

pub fn spec() -> ModuleSpec {
    let fields = [
        ("created", FieldType::Instant),
        ("listing", FieldType::Text),
        ("snapshot", FieldType::Text),
        ("summary", FieldType::Text),
        ("transcript", FieldType::Text),
    ];
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![Resource {
                name: RESOURCE.into(),
                version: VERSION,
                provider_keys: true,
                fields: fields
                    .into_iter()
                    .map(|(name, kind)| {
                        (
                            name.into(),
                            Field {
                                kind,
                                required: true,
                                nullable: false,
                                meaning: None,
                                choices: vec![],
                                fields: None,
                                items: None,
                            },
                        )
                    })
                    .collect(),
            }],
        },
        "Meetings",
        "Record meetings, review summaries and transcripts, and manage Adam’s access",
        ModuleKind::Module,
    );
    spec.storage.push(StorageAccess {
        resource: RESOURCE.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Save completed meetings and read the account’s meeting library",
    });
    spec.exports.push(Export {
        id: ACTIVITY_EXPORT,
        resource: RESOURCE.into(),
        schema: ACTIVITY_SCHEMA,
        fields: vec!["created", "listing"],
        purpose: "Export meeting identity, title, time and duration to Timeline",
        activity: None,
    });
    spec.slots.push(Slot {
        id: "workspace",
        capacity: 1,
    });
    spec.functions = &FUNCTIONS;
    spec
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    meeting: Value,
    summary: String,
    transcript: String,
}
impl Capture {
    pub fn analyzed_id(&self) -> Option<Uuid> {
        self.meeting["analysis"]["action_keys"]
            .as_array()?
            .first()?;
        self.meeting["id"].as_str()?.parse().ok()
    }
}

fn recorded_frames(snapshot: &Value) -> u64 {
    ["mic_frames", "system_frames"]
        .iter()
        .filter_map(|key| snapshot[*key].as_u64())
        .max()
        .unwrap_or(0)
}

#[derive(Deserialize, Serialize)]
struct Listing {
    id: Uuid,
    title: String,
    state: String,
    revision: i64,
    created_ms: i64,
    updated_ms: i64,
    has_transcript: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
}

#[derive(Serialize)]
pub struct Excerpt {
    meeting_id: Uuid,
    title: String,
    created_ms: i64,
    text: String,
}

impl Excerpt {
    pub fn text(&self) -> &str {
        &self.text
    }
}

pub struct Meetings<'a>(pub &'a StorageHost);

#[derive(Clone)]
pub struct MeetingReader {
    scope: ScopedStorage,
    last: Arc<Mutex<Option<Arc<LastSnapshot>>>>,
}

// Bound retained JSON across all sessions. An exhausted budget simply
// falls back to the same full read as a first visit.
static SNAPSHOT_BYTES: Semaphore = Semaphore::const_new(16 * 1024 * 1024);
struct LastSnapshot {
    id: Uuid,
    digest: Vec<u8>,
    text: String,
    _budget: SemaphorePermit<'static>,
}

impl MeetingReader {
    pub async fn search(&self, offset: u32, limit: u32, search: Option<String>) -> Result<Value> {
        let search = search
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if search
            .as_ref()
            .is_some_and(|value| value.chars().count() > 200)
        {
            return Err(StorageError::Invalid("meeting search is too long".into()));
        }
        let scope = &self.scope;
        let rows = scope
            .read_rows(
                MODULE,
                RESOURCE,
                stmt(
                    "SELECT * FROM vox_storage.meeting_page($1,$2,$3,$4,$5,$6)",
                    [
                        scope.tenant.into(),
                        scope.instance_id().into(),
                        scope.generation.into(),
                        i64::from(limit.clamp(1, 100)).into(),
                        i64::from(offset).into(),
                        search.into(),
                    ],
                ),
            )
            .await?;
        #[derive(Serialize)]
        struct SearchResult {
            #[serde(flatten)]
            listing: Listing,
            has_recap: bool,
        }
        let values: Vec<SearchResult> = rows
            .iter()
            .map(|row| {
                let listing: String = column(row, "listing")?;
                Ok(SearchResult {
                    listing: serde_json::from_str(&listing).map_err(|_| StorageError::Backend)?,
                    has_recap: column(row, "has_recap")?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(json!(values))
    }

    pub async fn get(&self, id: Uuid) -> Result<Value> {
        let last = self
            .last
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .filter(|saved| saved.id == id);
        let digest = last.as_ref().map(|saved| saved.digest.clone());
        let (_, body) = read_snapshot(&self.scope, id, digest)
            .await?
            .ok_or(StorageError::NotFound)?;
        let mut snapshot: Value = match body {
            Some(text) => {
                let value = decode_snapshot(&text)?;
                self.remember(id, text);
                value
            }
            None => decode_snapshot(&last.ok_or(StorageError::Backend)?.text)?,
        };
        if let Some(title) = snapshot["display_title"].as_str() {
            snapshot["title"] = json!(title);
        }
        Ok(snapshot)
    }

    fn remember(&self, id: Uuid, text: String) {
        if text.len() > 1024 * 1024 || Arc::strong_count(&self.last) == 1 {
            return;
        }
        let Ok(budget) = SNAPSHOT_BYTES.try_acquire_many(text.len() as u32) else {
            return;
        };
        let saved = Arc::new(LastSnapshot {
            id,
            digest: Sha256::digest(text.as_bytes()).to_vec(),
            text,
            _budget: budget,
        });
        let Ok(mut slot) = self.last.lock() else {
            return;
        };
        let expected = Arc::downgrade(&saved);
        *slot = Some(saved);
        let last = Arc::downgrade(&self.last);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(90)).await;
            if let (Some(last), Some(expected)) = (last.upgrade(), expected.upgrade())
                && let Ok(mut slot) = last.lock()
                && slot
                    .as_ref()
                    .is_some_and(|saved| Arc::ptr_eq(saved, &expected))
            {
                *slot = None;
            }
        });
    }
}

fn decode_snapshot(text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|_| StorageError::Backend)
}

async fn snapshot(scope: &ScopedStorage, id: Uuid) -> Result<Option<(Uuid, Value)>> {
    let Some((row, body)) = read_snapshot(scope, id, None).await? else {
        return Ok(None);
    };
    Ok(Some((
        row,
        decode_snapshot(&body.ok_or(StorageError::Backend)?)?,
    )))
}

// A missing row remains a 404. Only a matching hash of the live, authorized
// snapshot suppresses the large payload on the Postgres connection.
async fn read_snapshot(
    scope: &ScopedStorage,
    id: Uuid,
    digest: Option<Vec<u8>>,
) -> Result<Option<(Uuid, Option<String>)>> {
    let row = scope
        .read_rows(
            MODULE,
            RESOURCE,
            stmt(
                "SELECT id, CASE WHEN $5::bytea IS NULL THEN f_snapshot
                         WHEN sha256(convert_to(f_snapshot,'UTF8')) = $5 THEN NULL
                         ELSE f_snapshot END AS f_snapshot
         FROM vox_storage.meeting_snapshot($1,$2,$3,$4)",
                [
                    scope.tenant.into(),
                    scope.instance_id().into(),
                    scope.generation.into(),
                    id.to_string().into(),
                    digest.into(),
                ],
            ),
        )
        .await?
        .pop();
    row.map(|row| Ok((column(&row, "id")?, column(&row, "f_snapshot")?)))
        .transpose()
}

impl Meetings<'_> {
    pub async fn initialize(storage: &StorageHost) -> Result<()> {
        let spec = crate::modules::spec(MODULE).ok_or(StorageError::NotFound)?;
        storage.provision(&spec.manifest()).await
    }

    async fn scope(&self, tenant: Uuid) -> Result<ScopedStorage> {
        if let Some(scope) = self
            .0
            .active_module_scope(&self.0.admin, tenant, MODULE)
            .await?
        {
            return Ok(scope);
        }
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [format!("{MODULE}:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        if let Some(scope) = self.0.active_module_scope(&tx, tenant, MODULE).await? {
            tx.commit().await.map_err(backend)?;
            return Ok(scope);
        }
        let scope = self
            .0
            .grant_installed_module_in(&tx, tenant, MODULE)
            .await?;
        tx.execute(stmt(
            "INSERT INTO vox_storage.module_links
                (id, tenant_id, source_instance, source_module, source_export, target_module, target_input, source_resource)
             VALUES ($1,$2,$3,'meetings','activity','timeline','activity','records')
             ON CONFLICT DO NOTHING",
            [Uuid::new_v4().into(), tenant.into(), scope.instance_id().into()],
        )).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(scope)
    }

    pub async fn instance(&self, tenant: Uuid) -> Result<Uuid> {
        Ok(self.scope(tenant).await?.instance_id())
    }

    // Serialize capture publication and a user rename so future capture revisions
    // preserve the display title, including when the desktop retries a publish.
    async fn lock_meeting(&self, tenant: Uuid, id: Uuid) -> Result<sea_orm::DatabaseTransaction> {
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [format!("meeting-record:{tenant}:{id}").into()],
        ))
        .await
        .map_err(backend)?;
        Ok(tx)
    }

    pub async fn save(&self, tenant: Uuid, mut capture: Capture) -> Result<()> {
        let invalid = || StorageError::Invalid("invalid completed meeting snapshot".into());
        let mut listing: Listing = serde_json::from_value({
            let mut value = capture.meeting.clone();
            let frames = recorded_frames(&value);
            let object = value.as_object_mut().ok_or_else(invalid)?;
            // Match Desktop's 16 kHz timeline, independent of transcript and rename times.
            object.insert("duration_ms".into(), frames.div_ceil(16).into());
            object.insert(
                "has_transcript".into(),
                (!capture.transcript.is_empty()).into(),
            );
            value
        })
        .map_err(|_| invalid())?;
        if listing.id.is_nil()
            || listing.revision < 0
            || !matches!(
                listing.state.as_str(),
                "captured" | "partial" | "interrupted" | "transcript_ready"
            )
            || listing.title.trim().is_empty()
            || listing.title.chars().count() > 200
            || capture.summary.len() > 96_000
            || capture.transcript.len() > 800_000
        {
            return Err(invalid());
        }
        let created = DateTime::<Utc>::from_timestamp_millis(listing.created_ms)
            .ok_or_else(invalid)?
            .to_rfc3339();
        let scope = self.scope(tenant).await?;
        let lock = self.lock_meeting(tenant, listing.id).await?;
        let previous = snapshot(&scope, listing.id).await?.map(|(_, body)| body);
        let capture_revision = listing.revision;
        speakers::restore(&mut capture, previous.as_ref(), &mut listing)?;
        let snapshot_obj = capture.meeting.as_object_mut().ok_or_else(invalid)?;
        snapshot_obj.remove("display_title");
        if let Some(previous) = previous
            && let Some(title) = previous["display_title"].as_str()
        {
            listing.title = title.into();
            snapshot_obj.insert("display_title".into(), json!(title));
        }
        let snapshot = serde_json::to_string(&capture.meeting).map_err(|_| invalid())?;
        if snapshot.len() > 18_000_000 {
            return Err(invalid());
        }
        let data = [
            ("created".into(), json!(created)),
            (
                "listing".into(),
                json!(serde_json::to_string(&listing).map_err(|_| invalid())?),
            ),
            ("snapshot".into(), json!(snapshot)),
            ("summary".into(), json!(capture.summary)),
            ("transcript".into(), json!(capture.transcript)),
        ]
        .into_iter()
        .collect();
        let saved = scope
            .upsert(
                RESOURCE,
                Upsert {
                    schema_version: VERSION,
                    provider_key: listing.id.to_string(),
                    order: SourceOrder::Revision(capture_revision),
                    data,
                },
            )
            .await?;
        lock.commit().await.map_err(backend)?;
        if !capture.meeting["analysis"].is_null() {
            crate::tasks::Tasks::from_host(self.0)
                .follow_up(tenant, &capture.meeting)
                .await?;
        }
        if saved.changed {
            self.0.activity.publish(
                tenant,
                crate::activity::Activity::MeetingChanged { id: listing.id },
            );
        }
        Ok(())
    }

    pub(crate) async fn recorded_time(
        &self,
        tenant: Uuid,
        now: DateTime<Utc>,
        zone: &str,
    ) -> Result<i64> {
        crate::modules::spec(MODULE)
            .ok_or(StorageError::Denied)?
            .function::<RecordedTime>()?;
        let Some(scope) = self
            .0
            .active_module_scope(&self.0.admin, tenant, MODULE)
            .await?
        else {
            return Ok(0);
        };
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        // Merge overlaps and clip each interval at local midnight and the current instant.
        let row=tx.query_one(stmt(format!("WITH clips AS (
          SELECT greatest(f_created,date_trunc('day',$3::timestamptz,$4)) AS start_at,
          least($3,f_created + interval '1 millisecond' * coalesce((f_listing::jsonb->>'duration_ms')::bigint,
            (SELECT greatest(mic_frames,system_frames,0)/16 FROM json_to_record(f_snapshot::json) AS tracks(mic_frames bigint,system_frames bigint)))) AS end_at
          FROM {table} WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL AND f_created < $3
        ), merged AS (SELECT unnest(range_agg(tstzrange(start_at,end_at,'[)'))) AS span FROM clips WHERE end_at>start_at)
        SELECT coalesce(floor(sum(extract(epoch FROM upper(span)-lower(span)))),0)::bigint AS seconds FROM merged"),
        [tenant.into(),scope.instance_id().into(),now.into(),zone.into()])).await.map_err(backend)?.ok_or(StorageError::Backend)?;
        tx.commit().await.map_err(backend)?;
        column(&row, "seconds")
    }
    pub async fn list(&self, tenant: Uuid, offset: u32, limit: u32) -> Result<Value> {
        self.search(tenant, offset, limit, None).await
    }

    pub async fn search(
        &self,
        tenant: Uuid,
        offset: u32,
        limit: u32,
        search: Option<String>,
    ) -> Result<Value> {
        self.reader(tenant)
            .await?
            .search(offset, limit, search)
            .await
    }

    pub async fn reader(&self, tenant: Uuid) -> Result<MeetingReader> {
        Ok(MeetingReader {
            scope: self.scope(tenant).await?,
            last: Default::default(),
        })
    }

    pub async fn get(&self, tenant: Uuid, id: Uuid) -> Result<Value> {
        self.reader(tenant).await?.get(id).await
    }

    pub async fn rename(&self, tenant: Uuid, id: Uuid, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 200 || title.chars().any(char::is_control) {
            return Err(StorageError::Invalid(
                "meeting title must be 1 to 200 characters".into(),
            ));
        }
        self.edit_record(tenant, id, |listing, snapshot, _| {
            if listing.title == title {
                return Ok(false);
            }
            listing.title = title.into();
            snapshot["display_title"] = json!(title);
            Ok(true)
        })
        .await
    }

    pub async fn rename_speaker(&self, tenant: Uuid, id: Uuid, edit: SpeakerRename) -> Result<()> {
        self.edit_record(tenant, id, |listing, snapshot, data| {
            let current = data
                .get("transcript")
                .and_then(Value::as_str)
                .ok_or(StorageError::Backend)?;
            let body = speakers::rename(snapshot, current, &edit)?;
            data.insert("transcript".into(), json!(body));
            listing.revision = snapshot["revision"].as_i64().ok_or(StorageError::Backend)?;
            Ok(true)
        })
        .await
    }

    async fn edit_record(
        &self,
        tenant: Uuid,
        id: Uuid,
        edit: impl FnOnce(&mut Listing, &mut Value, &mut vox_connections::Data) -> Result<bool>,
    ) -> Result<()> {
        let scope = self.scope(tenant).await?;
        let lock = self.lock_meeting(tenant, id).await?;
        let (record_id, mut snapshot) =
            snapshot(&scope, id).await?.ok_or(StorageError::NotFound)?;
        let mut record = scope
            .get(RESOURCE, record_id)
            .await?
            .ok_or(StorageError::NotFound)?;
        let source = record
            .data
            .get("listing")
            .and_then(Value::as_str)
            .ok_or(StorageError::Backend)?;
        let mut listing: Listing =
            serde_json::from_str(source).map_err(|_| StorageError::Backend)?;
        let changed = edit(&mut listing, &mut snapshot, &mut record.data)?;
        if changed {
            let body = serde_json::to_string(&snapshot).map_err(|_| StorageError::Backend)?;
            if body.len() > 18_000_000 {
                return Err(StorageError::Invalid("Meeting is too large".into()));
            }
            record.data.insert(
                "listing".into(),
                json!(serde_json::to_string(&listing).map_err(|_| StorageError::Backend)?),
            );
            record.data.insert("snapshot".into(), json!(body));
            scope
                .update(
                    RESOURCE,
                    record_id,
                    Update {
                        operation_id: Uuid::new_v4(),
                        expected_revision: record.receipt.revision,
                        schema_version: VERSION,
                        data: record.data,
                    },
                )
                .await?;
        }
        lock.commit().await.map_err(backend)?;
        if changed {
            self.0
                .activity
                .publish(tenant, crate::activity::Activity::MeetingChanged { id });
        }
        Ok(())
    }

    async fn excerpt(
        &self,
        tenant: Uuid,
        id: Option<Uuid>,
        view: crate::connections::meeting_access::MeetingView,
    ) -> Result<Excerpt> {
        use crate::connections::meeting_access::MeetingView;
        let field = match view {
            MeetingView::Summary => "f_summary",
            MeetingView::Transcript => "f_transcript",
        };
        let scope = self.scope(tenant).await?;
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        let row = tx
            .query_one(stmt(
                format!(
                    "SELECT f_listing, {field} AS excerpt FROM {table}
             WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
             AND ($3::text IS NULL OR provider_key=$3)
             ORDER BY f_created DESC, id DESC LIMIT 1"
                ),
                [
                    tenant.into(),
                    scope.instance_id().into(),
                    id.map(|id| id.to_string()).into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::NotFound)?;
        tx.commit().await.map_err(backend)?;
        let listing: String = column(&row, "f_listing")?;
        let listing: Listing = serde_json::from_str(&listing).map_err(|_| StorageError::Backend)?;
        let text: String = column(&row, "excerpt")?;
        if text.is_empty() {
            return Err(StorageError::NotFound);
        }
        Ok(Excerpt {
            meeting_id: listing.id,
            title: listing.title,
            created_ms: listing.created_ms,
            text,
        })
    }
}

impl ReadSummary {
    pub(crate) async fn commitments(
        &self,
        service: &crate::connections::ConnectionService,
        tenant: Uuid,
        id: Uuid,
    ) -> crate::connections::Result<Vec<crate::tasks::plans::Source>> {
        if !service.meeting_access(tenant).await?.summary {
            return Ok(Vec::new());
        }
        let meeting = service.meetings().get(tenant, id).await?;
        Ok(crate::tasks::plans::meeting_sources(
            id,
            &meeting["analysis"],
        ))
    }

    pub(crate) async fn read(
        &self,
        service: &crate::connections::ConnectionService,
        tenant: Uuid,
        id: Option<Uuid>,
    ) -> crate::connections::Result<Excerpt> {
        read_excerpt(
            service,
            tenant,
            id,
            crate::connections::meeting_access::MeetingView::Summary,
        )
        .await
    }
}

impl ReadTranscript {
    pub(crate) async fn read(
        &self,
        service: &crate::connections::ConnectionService,
        tenant: Uuid,
        id: Option<Uuid>,
    ) -> crate::connections::Result<Excerpt> {
        read_excerpt(
            service,
            tenant,
            id,
            crate::connections::meeting_access::MeetingView::Transcript,
        )
        .await
    }
}

async fn read_excerpt(
    service: &crate::connections::ConnectionService,
    tenant: Uuid,
    id: Option<Uuid>,
    view: crate::connections::meeting_access::MeetingView,
) -> crate::connections::Result<Excerpt> {
    if !service.meeting_access(tenant).await?.allows(view) {
        return Err(StorageError::Denied.into());
    }
    Ok(service.meetings().excerpt(tenant, id, view).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{
        ConnectionService,
        meeting_access::{MeetingAccessUpdate, MeetingView},
    };

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn saved_meetings_use_scoped_storage_and_separate_agent_grants() {
        let admin = std::env::var("VOX_TEST_ADMIN_URL").unwrap();
        let runtime = std::env::var("VOX_TEST_RUNTIME_URL").unwrap();
        let storage = StorageHost::connect(&admin, &runtime).await.unwrap();
        Meetings::initialize(&storage).await.unwrap();
        crate::timeline::Timeline::initialize(&storage)
            .await
            .unwrap();
        let owner = Uuid::new_v4();
        let stranger = Uuid::new_v4();
        storage
            .admin
            .execute(stmt(
                "INSERT INTO auth.users (id) VALUES ($1), ($2)",
                [owner.into(), stranger.into()],
            ))
            .await
            .unwrap();
        let service = ConnectionService::new(storage, &[5; 32], None, None).unwrap();
        let id = Uuid::new_v4();
        let capture = || Capture {
            meeting: json!({
                "id": id, "title":"Fixture call", "state":"captured", "revision":3,
                "created_ms":1700000000000_i64, "updated_ms":1700000000100_i64,
                "mic_frames":480000, "system_frames":160000,
                "tracks":[{"source":"mic","segments":[{"id":"m1","start_ms":0,"speaker":"Speaker 1","text":"Private transcript"}]}],
            }),
            summary: "Approved summary".into(),
            transcript: "[Speaker 1 0 ms] Private transcript\n".into(),
        };
        service.meetings().save(owner, capture()).await.unwrap();
        service.meetings().save(owner, capture()).await.unwrap();
        let now = DateTime::from_timestamp_millis(1700000060000).unwrap();
        assert_eq!(
            service
                .meetings()
                .recorded_time(owner, now, "UTC")
                .await
                .unwrap(),
            30
        );
        let links = service.module_links();
        links.deliver().await.unwrap();
        let active = links.timeline_inputs(owner).await.unwrap();
        assert_eq!(active.len(), 1);
        let page = service
            .timeline()
            .query(owner, crate::timeline::Query::default(), &active)
            .await
            .unwrap();
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]["event"]["content"],
            json!({ "meeting_id": id, "duration_seconds": 30 })
        );
        assert_eq!(events[0]["evidence"][0]["source_type"], "meetings");
        assert_eq!(events[0]["event"]["ended_at"], "2023-11-14T22:13:50Z");
        assert!(!page.to_string().contains("Private transcript"));
        let timeline_id = events[0]["event"]["id"].clone();
        let page = service.meetings().list(owner, 0, 20).await.unwrap();
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["id"], id.to_string());
        assert!(page[0].get("tracks").is_none());
        let reader = service.meetings().reader(owner).await.unwrap();
        assert_eq!(
            reader.clone().get(id).await.unwrap()["title"],
            "Fixture call"
        );
        let saved = reader.last.lock().unwrap().clone().unwrap();
        assert!(
            read_snapshot(&reader.scope, id, Some(saved.digest.clone()))
                .await
                .unwrap()
                .unwrap()
                .1
                .is_none()
        );
        assert_eq!(reader.get(id).await.unwrap()["title"], "Fixture call");
        assert!(matches!(
            reader.get(Uuid::new_v4()).await,
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            service.meetings().get(stranger, id).await,
            Err(StorageError::NotFound)
        ));
        assert!(
            service
                .meetings()
                .rename(stranger, id, "Other tenant")
                .await
                .is_err()
        );
        service
            .meetings()
            .rename(owner, id, "Launch readiness")
            .await
            .unwrap();
        assert_eq!(
            reader.clone().get(id).await.unwrap()["title"],
            "Launch readiness"
        );
        // Retried and newer captures must retain the title and remain searchable.
        service.meetings().save(owner, capture()).await.unwrap();
        let change = || SpeakerRename {
            source: "mic".into(),
            previous: "Speaker 1".into(),
            name: "Priya".into(),
            revision: 3,
        };
        assert!(
            service
                .meetings()
                .rename_speaker(stranger, id, change())
                .await
                .is_err()
        );
        service
            .meetings()
            .rename_speaker(owner, id, change())
            .await
            .unwrap();
        assert!(
            service
                .meetings()
                .rename_speaker(owner, id, change())
                .await
                .is_err()
        );
        assert_eq!(
            reader.get(id).await.unwrap()["tracks"][0]["segments"][0]["speaker"],
            "Priya"
        );
        service.meetings().save(owner, capture()).await.unwrap();
        let mut newer = capture();
        newer.meeting["revision"] = json!(4);
        newer.meeting["title"] = json!("AI-generated title");
        service.meetings().save(owner, newer).await.unwrap();
        assert_eq!(
            service.meetings().get(owner, id).await.unwrap()["title"],
            "Launch readiness"
        );
        links.deliver().await.unwrap();
        let page = service
            .timeline()
            .query(owner, crate::timeline::Query::default(), &active)
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["events"][0]["event"]["id"], timeline_id);
        assert_eq!(page["events"][0]["event"]["title"], "Launch readiness");
        links.delete(owner, active[0]).await.unwrap();
        service.meetings().instance(owner).await.unwrap();
        assert!(links.timeline_inputs(owner).await.unwrap().is_empty());
        assert_eq!(
            service
                .timeline()
                .query(owner, crate::timeline::Query::default(), &[])
                .await
                .unwrap()["events"],
            json!([])
        );
        service
            .meetings()
            .0
            .admin
            .execute_unprepared(include_str!(
                "../supabase/migrations/20261213000000_meetings_timeline.sql"
            ))
            .await
            .unwrap();
        links.deliver().await.unwrap();
        let backfilled = links.timeline_inputs(owner).await.unwrap();
        let page = service
            .timeline()
            .query(owner, crate::timeline::Query::default(), &backfilled)
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["events"][0]["event"]["title"], "Launch readiness");
        for (tenant, term, expected) in [
            (owner, "  LAUNCH ", 1),
            (owner, "Fixture", 0),
            (stranger, "Launch", 0),
        ] {
            let page = service
                .meetings()
                .search(tenant, 0, 20, Some(term.into()))
                .await
                .unwrap();
            assert_eq!(page.as_array().unwrap().len(), expected);
            if expected == 1 {
                assert_eq!(page[0]["id"], id.to_string());
                assert_eq!(page[0]["has_recap"], true);
                assert_eq!(page[0]["duration_ms"], 30_000);
            }
        }
        assert!(
            service
                .meeting_excerpt(owner, Some(id), MeetingView::Summary)
                .await
                .is_err()
        );
        service
            .set_meeting_access(
                owner,
                MeetingAccessUpdate {
                    summary: Some(true),
                    transcript: None,
                },
            )
            .await
            .unwrap();
        let excerpt = service
            .meeting_excerpt(owner, None, MeetingView::Summary)
            .await
            .unwrap();
        assert_eq!(excerpt.meeting_id, id);
        assert_eq!(excerpt.text(), "Approved summary");
        assert!(
            service
                .meeting_excerpt(owner, Some(id), MeetingView::Transcript)
                .await
                .is_err()
        );

        let voice = service.issue_desktop_voice(owner).await.unwrap();
        assert_eq!(
            service
                .active_desktop_owner(voice.session_id)
                .await
                .unwrap(),
            None
        );
        let redeemed = service
            .redeem_desktop_voice(voice.ticket)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            service
                .active_desktop_owner(redeemed.session_id)
                .await
                .unwrap(),
            Some(owner)
        );
        assert!(
            service
                .redeem_desktop_voice(voice.ticket)
                .await
                .unwrap()
                .is_none()
        );
        service
            .meetings()
            .0
            .admin
            .execute(stmt(
                "UPDATE public.voice_sessions SET status='ended' WHERE id=$1",
                [redeemed.session_id.into()],
            ))
            .await
            .unwrap();
        assert!(
            service
                .active_desktop_owner(redeemed.session_id)
                .await
                .unwrap()
                .is_none()
        );
        let search = crate::modules::spec(MODULE)
            .unwrap()
            .function::<discovery::Search>()
            .unwrap();
        let client = reqwest::Client::new();
        let mut q = discovery::Query {
            topic: "approved".into(),
            source: None,
            from: None,
            until: None,
        };
        assert!(
            search
                .run(&service, stranger, &q, "UTC", &client)
                .await
                .is_err()
        );
        let hits = search
            .run(&service, owner, &q, "UTC", &client)
            .await
            .unwrap();
        assert_eq!(hits[0].reference.meeting_id, id);
        assert!(
            hits.iter()
                .all(|h| h.reference.projection == "summary" && !h.text.contains("Private"))
        );
        for topic in ["Launch readiness", ""] {
            q.topic = topic.into();
            let fast = search
                .run(&service, owner, &q, "UTC", &client)
                .await
                .unwrap();
            assert_eq!(fast[0].reference.meeting_id, id);
            assert_eq!(fast[0].text, "Approved summary");
        }
        q.from = chrono::NaiveDate::from_ymd_opt(2025, 1, 1);
        assert!(
            search
                .run(&service, owner, &q, "UTC", &client)
                .await
                .unwrap()
                .is_empty()
        );
        q.from = None;
        q.source = Some("Slack".into());
        assert!(
            search
                .run(&service, owner, &q, "UTC", &client)
                .await
                .unwrap()
                .is_empty()
        );
        q.source = None;
        service
            .set_meeting_access(
                owner,
                MeetingAccessUpdate {
                    summary: Some(false),
                    transcript: Some(true),
                },
            )
            .await
            .unwrap();
        q.topic = "private".into();
        let hits = search
            .run(&service, owner, &q, "UTC", &client)
            .await
            .unwrap();
        assert!(hits.iter().all(|h| h.reference.projection == "transcript"));
        assert!(hits[0].text.contains("Priya: Private transcript"));
        assert!(
            service
                .meeting_excerpt(owner, Some(id), MeetingView::Transcript)
                .await
                .unwrap()
                .text
                .contains("[Priya 0 ms]")
        );
        service
            .set_meeting_access(
                owner,
                MeetingAccessUpdate {
                    summary: None,
                    transcript: Some(false),
                },
            )
            .await
            .unwrap();
        assert!(
            search
                .run(&service, owner, &q, "UTC", &client)
                .await
                .is_err()
        );
        let meetings = service.meetings();
        let scope = meetings.scope(owner).await.unwrap();
        // Simulate a pre-duration listing. The page should recover its length
        // from the existing snapshot without returning private meeting data.
        let (record_id, _) = snapshot(&scope, id).await.unwrap().unwrap();
        let record = scope.get(RESOURCE, record_id).await.unwrap().unwrap();
        let mut data = record.data;
        let mut listing: Value = serde_json::from_str(data["listing"].as_str().unwrap()).unwrap();
        listing.as_object_mut().unwrap().remove("duration_ms");
        data.insert("listing".into(), json!(listing.to_string()));
        scope
            .update(
                RESOURCE,
                record_id,
                Update {
                    operation_id: Uuid::new_v4(),
                    expected_revision: record.receipt.revision,
                    schema_version: VERSION,
                    data,
                },
            )
            .await
            .unwrap();
        let legacy = meetings.list(owner, 0, 20).await.unwrap();
        assert_eq!(legacy[0]["duration_ms"], 30_000);
        assert!(legacy[0].get("tracks").is_none());
        reader.clone().get(id).await.unwrap();
        meetings.0.revoke(owner, scope.instance_id()).await.unwrap();
        assert!(matches!(reader.get(id).await, Err(StorageError::Denied)));
        assert!(matches!(
            snapshot(&scope, id).await,
            Err(StorageError::Denied)
        ));
    }
}
