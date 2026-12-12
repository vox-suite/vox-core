//! Meetings data lives in the single Database module. Capture runs on Desktop.
pub mod transcription;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, Field, FieldType, FunctionOperation, Manifest, ModelAccess, ModuleFunction,
    ModuleKind, ModuleSpec, RegisteredFunction, Resource, Result, Slot, SourceOrder, Storage,
    StorageAccess, StorageError, Upsert,
};

use crate::{
    ScopedStorage, StorageHost, backend, column,
    policy::Operation,
    provisioning::{registered, resource_lock},
    stmt,
};

pub const MODULE: &str = "meetings";
const RESOURCE: &str = "records";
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

static FUNCTIONS: [RegisteredFunction; 3] = [
    RegisteredFunction::new(&ReadSummary),
    RegisteredFunction::new(&ReadTranscript),
    RegisteredFunction::new(&transcription::TranscribeTrack),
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

#[derive(Deserialize, Serialize)]
struct Listing {
    id: Uuid,
    title: String,
    state: String,
    revision: i64,
    created_ms: i64,
    updated_ms: i64,
    has_transcript: bool,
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

async fn find_scope(db: &impl ConnectionTrait, tenant: Uuid) -> Result<Option<Uuid>> {
    db.query_one(stmt(
        "SELECT instance_id FROM vox_storage.bindings WHERE tenant_id=$1 AND module=$2 AND active",
        [tenant.into(), MODULE.into()],
    ))
    .await
    .map_err(backend)?
    .as_ref()
    .map(|row| column(row, "instance_id"))
    .transpose()
}

impl Meetings<'_> {
    pub async fn initialize(storage: &StorageHost) -> Result<()> {
        let spec = crate::modules::spec(MODULE).ok_or(StorageError::NotFound)?;
        storage.provision(&spec.manifest()).await
    }

    async fn scope(&self, tenant: Uuid) -> Result<ScopedStorage> {
        if let Some(id) = find_scope(&self.0.admin, tenant).await? {
            return self.0.open(tenant, id).await;
        }
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [format!("{MODULE}:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        if let Some(id) = find_scope(&tx, tenant).await? {
            tx.commit().await.map_err(backend)?;
            return self.0.open(tenant, id).await;
        }
        let scope = self
            .0
            .grant_installed_module_in(&tx, tenant, MODULE)
            .await?;
        tx.commit().await.map_err(backend)?;
        Ok(scope)
    }

    pub async fn save(&self, tenant: Uuid, capture: Capture) -> Result<()> {
        let invalid = || StorageError::Invalid("invalid completed meeting snapshot".into());
        let listing: Listing = serde_json::from_value({
            let mut value = capture.meeting.clone();
            let object = value.as_object_mut().ok_or_else(invalid)?;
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
            || capture.transcript.len() > 96_000
        {
            return Err(invalid());
        }
        let created = DateTime::<Utc>::from_timestamp_millis(listing.created_ms)
            .ok_or_else(invalid)?
            .to_rfc3339();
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
        self.scope(tenant)
            .await?
            .upsert(
                RESOURCE,
                Upsert {
                    schema_version: VERSION,
                    provider_key: listing.id.to_string(),
                    order: SourceOrder::Revision(listing.revision),
                    data,
                },
            )
            .await?;
        Ok(())
    }

    async fn read_scope(
        &self,
        tenant: Uuid,
    ) -> Result<(ScopedStorage, sea_orm::DatabaseTransaction, String)> {
        let scope = self.scope(tenant).await?;
        let (tx, _) = scope.transaction(Some(RESOURCE), Operation::Read).await?;
        resource_lock(&tx, MODULE, RESOURCE, true).await?;
        let resource = registered(&tx, MODULE, RESOURCE)
            .await?
            .ok_or(StorageError::NotFound)?;
        Ok((scope, tx, format!("vox_storage.{}", resource.table())))
    }

    pub async fn list(&self, tenant: Uuid, offset: u32, limit: u32) -> Result<Value> {
        let (scope, tx, table) = self.read_scope(tenant).await?;
        let rows = tx
            .query_all(stmt(
                format!(
                    "SELECT f_listing AS listing
             FROM {table} WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
             ORDER BY f_created DESC, id DESC LIMIT $3 OFFSET $4"
                ),
                [
                    tenant.into(),
                    scope.instance_id().into(),
                    i64::from(limit.clamp(1, 100)).into(),
                    i64::from(offset).into(),
                ],
            ))
            .await
            .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        let values: Vec<Listing> = rows
            .iter()
            .map(|row| {
                let listing: String = column(row, "listing")?;
                serde_json::from_str(&listing).map_err(|_| StorageError::Backend)
            })
            .collect::<Result<_>>()?;
        Ok(json!(values))
    }

    pub async fn get(&self, tenant: Uuid, id: Uuid) -> Result<Value> {
        let (scope, tx, table) = self.read_scope(tenant).await?;
        let row = tx
            .query_one(stmt(
                format!(
                    "SELECT f_snapshot FROM {table}
             WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL AND provider_key=$3"
                ),
                [
                    tenant.into(),
                    scope.instance_id().into(),
                    id.to_string().into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::NotFound)?;
        tx.commit().await.map_err(backend)?;
        let snapshot: String = column(&row, "f_snapshot")?;
        serde_json::from_str(&snapshot).map_err(|_| StorageError::Backend)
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
        let (scope, tx, table) = self.read_scope(tenant).await?;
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
                "tracks":[{"source":"mic","segments":[{"text":"Private transcript"}]}],
            }),
            summary: "Approved summary".into(),
            transcript: "Private transcript".into(),
        };
        service.meetings().save(owner, capture()).await.unwrap();
        service.meetings().save(owner, capture()).await.unwrap();
        let page = service.meetings().list(owner, 0, 20).await.unwrap();
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["id"], id.to_string());
        assert!(page[0].get("tracks").is_none());
        assert_eq!(
            service.meetings().get(owner, id).await.unwrap()["title"],
            "Fixture call"
        );
        assert!(service.meetings().get(stranger, id).await.is_err());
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
    }
}
