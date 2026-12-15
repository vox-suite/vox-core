use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseTransaction, QueryResult, TransactionTrait};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::{Uuid, uuid};
use vox_connections::{
    ActivityChange, Create, Data, Delete, Field, FieldType, Manifest, Resource, Result,
    SourceOrder, Storage, StorageError, Update, Upsert,
};

use crate::policy::Operation;
use crate::provisioning::{registered, resource_lock};
use crate::{ScopedStorage, StorageHost, backend, column, stmt};

pub const MODULE: &str = "timeline";
pub const RESOURCE: &str = "events";
pub const INPUT: &str = "activity";
pub const CREATE_ENTRY: &str = "create_timeline_entry";
pub const UPDATE_ENTRY: &str = "update_timeline_entry";
pub const FETCH_ENTRIES: &str = "fetch_timeline_entries";

pub(crate) fn capabilities() -> Value {
    json!([
        {"id": CREATE_ENTRY, "label": "Create timeline entry", "icon": "calendar-plus", "purpose": "Save a new user-owned Timeline entry.", "operation": "create", "input_schema": "timeline.create_entry.v1", "output_schema": "timeline.entry.v1"},
        {"id": UPDATE_ENTRY, "label": "Update timeline entry", "icon": "pencil", "purpose": "Edit an existing user-owned Timeline entry.", "operation": "update", "input_schema": "timeline.update_entry.v1", "output_schema": "vox.empty.v1"},
        {"id": FETCH_ENTRIES, "label": "Fetch timeline entries", "icon": "calendar-search", "purpose": "Fetch entries in a time range, with an optional source filter.", "operation": "read", "input_schema": "timeline.query.v1", "output_schema": "timeline.entry_page.v1"}
    ])
}
pub const ACTIVITY_SCHEMA: &str = "timeline.activity.v1";
const GROUP: Uuid = uuid!("2c37ca76-c143-4d7f-a5c2-5e0aef2771f5");
const EVENT_TYPE: Uuid = uuid!("7bf861d1-5457-43e0-bc29-31c49700302a");
const CATEGORY: &str = "activity";
const SCHEMA_VERSION: i32 = 2;
const VISIBLE: &str = "tenant_id = $1 AND instance_id = $2 AND deleted_at IS NULL
    AND f_source_withdrawn IS NOT TRUE AND (f_input_link IS NULL OR $3::jsonb ? f_input_link::text)";

pub fn manifest() -> Manifest {
    let fields = [
        ("title", FieldType::Text, true),
        ("summary", FieldType::Text, false),
        ("occurred_at", FieldType::Instant, true),
        ("ended_at", FieldType::Instant, false),
        ("time_precision", FieldType::Text, true),
        ("source_timezone", FieldType::Text, false),
        ("content_json", FieldType::Text, true),
        ("input_link", FieldType::Id, false),
        ("source_module", FieldType::Text, false),
        ("source_instance", FieldType::Id, false),
        ("source_record", FieldType::Id, false),
        ("source_withdrawn", FieldType::Boolean, false),
    ];
    Manifest {
        module: MODULE.into(),
        resources: vec![Resource {
            name: RESOURCE.into(),
            version: SCHEMA_VERSION,
            provider_keys: true,
            fields: fields
                .into_iter()
                .map(|(name, kind, required)| {
                    (
                        name.into(),
                        Field {
                            kind,
                            required,
                            nullable: !required,
                            meaning: None,
                            choices: Vec::new(),
                            fields: None,
                            items: None,
                        },
                    )
                })
                .collect(),
        }],
    }
}

pub struct Timeline<'a>(&'a StorageHost);

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub start_at: Option<DateTime<Utc>>,
    pub end_at: Option<DateTime<Utc>>,
    pub source: Option<String>,
    pub group_id: Option<Uuid>,
    pub group_value: Option<String>,
    pub event_type_id: Option<Uuid>,
    pub event_type_value: Option<String>,
    pub record_state: Option<String>,
    pub search: Option<String>,
    pub spending_only: Option<bool>,
    pub merchant: Option<String>,
    pub category: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaysQuery {
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub timezone: String,
    pub group_value: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateEvent {
    pub event_type_id: Option<Uuid>,
    pub event_type_value: Option<String>,
    pub group_id: Option<Uuid>,
    pub group_value: Option<String>,
    pub title: String,
    pub summary: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub time_precision: Option<String>,
    pub source_timezone: Option<String>,
    #[serde(default = "empty_object")]
    pub content: Value,
    pub confidence: Option<f64>,
    pub dedupe_key: Option<String>,
    #[serde(default)]
    pub evidence: Vec<ManualEvidence>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualEvidence {
    source_type: String,
    #[serde(default = "empty_object")]
    observation_metadata: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateEvent {
    pub title: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub summary: Option<Option<String>>,
    pub occurred_at: Option<DateTime<Utc>>,
    #[serde(default, deserialize_with = "present")]
    pub ended_at: Option<Option<DateTime<Utc>>>,
    pub content_fields: Option<serde_json::Map<String, Value>>,
}

fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

fn empty_object() -> Value {
    json!({})
}

fn invalid(message: &str) -> StorageError {
    StorageError::Invalid(message.into())
}

fn scope_filter(
    group_id: Option<Uuid>,
    group: Option<&str>,
    event_type_id: Option<Uuid>,
    event_type: Option<&str>,
) -> bool {
    group_id.is_none_or(|value| value == GROUP)
        && group.is_none_or(|value| value == CATEGORY)
        && event_type_id.is_none_or(|value| value == EVENT_TYPE)
        && event_type.is_none_or(|value| value == CATEGORY)
}

fn validated_title(title: &str) -> Result<&str> {
    let title = title.trim();
    if title.is_empty() || title.len() > 2000 {
        return Err(invalid("Timeline title must be 1 to 500 characters"));
    }
    if title.chars().count() > 500 {
        return Err(invalid("Timeline title must be 1 to 500 characters"));
    }
    Ok(title)
}

fn checked_times(start: DateTime<Utc>, end: Option<DateTime<Utc>>) -> Result<()> {
    if end.is_some_and(|end| end < start) {
        return Err(invalid("ending time precedes the start time"));
    }
    Ok(())
}

fn encode_cursor(time: DateTime<Utc>, id: Uuid) -> String {
    format!("{}:{id}", time.to_rfc3339())
}

fn decode_cursor(cursor: &str) -> Result<(DateTime<Utc>, Uuid)> {
    if cursor.len() > 96 {
        return Err(invalid("invalid Timeline cursor"));
    }
    let (time, id) = cursor
        .rsplit_once(':')
        .ok_or_else(|| invalid("invalid Timeline cursor"))?;
    let time = time
        .parse()
        .map_err(|_| invalid("invalid Timeline cursor time"))?;
    let id = id
        .parse()
        .map_err(|_| invalid("invalid Timeline cursor id"))?;
    Ok((time, id))
}

async fn find_instance(db: &impl ConnectionTrait, tenant: Uuid) -> Result<Option<Uuid>> {
    db.query_one(stmt(
        "SELECT instance_id FROM vox_storage.bindings WHERE tenant_id = $1 AND module = 'timeline' AND active",
        [tenant.into()],
    ))
    .await.map_err(backend)?
    .as_ref().map(|row| column(row, "instance_id")).transpose()
}

async fn read_table(scope: &ScopedStorage) -> Result<(DatabaseTransaction, String)> {
    let (tx, _) = scope.transaction(Some(RESOURCE), Operation::Read).await?;
    resource_lock(&tx, MODULE, RESOURCE, true).await?;
    let resource = registered(&tx, MODULE, RESOURCE)
        .await?
        .ok_or(StorageError::NotFound)?;
    Ok((tx, format!("vox_storage.{}", resource.table())))
}

impl<'a> Timeline<'a> {
    pub fn new(storage: &'a StorageHost) -> Self {
        Self(storage)
    }

    pub async fn initialize(storage: &StorageHost) -> Result<()> {
        storage.provision(&manifest()).await?;
        let tx = storage.admin.begin().await.map_err(backend)?;
        resource_lock(&tx, MODULE, RESOURCE, false).await?;
        let resource = registered(&tx, MODULE, RESOURCE)
            .await?
            .ok_or(StorageError::NotFound)?;
        tx.execute_unprepared(&format!(
            "CREATE INDEX IF NOT EXISTS timeline_events_order ON vox_storage.{}
             (tenant_id, instance_id, f_occurred_at DESC, id DESC) WHERE deleted_at IS NULL",
            resource.table(),
        ))
        .await
        .map_err(backend)?;
        tx.commit().await.map_err(backend)
    }

    pub(crate) async fn instance_id(&self, tenant: Uuid) -> Result<Uuid> {
        Ok(self.scope(tenant).await?.instance_id())
    }

    async fn scope(&self, tenant: Uuid) -> Result<ScopedStorage> {
        if let Some(instance) = find_instance(&self.0.admin, tenant).await? {
            return self.0.open(tenant, instance).await;
        }
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [format!("timeline:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        if let Some(instance) = find_instance(&tx, tenant).await? {
            tx.commit().await.map_err(backend)?;
            return self.0.open(tenant, instance).await;
        }
        let scope = self.0.grant_installed_module_in(&tx, tenant, MODULE).await?;
        tx.commit().await.map_err(backend)?;
        Ok(scope)
    }

    pub fn groups(&self) -> Value {
        json!([{ "id": GROUP, "value": CATEGORY, "label": "Activity", "ui_hint": {}, "sort_order": 0 }])
    }

    pub fn types(&self) -> Value {
        json!([{
            "id": EVENT_TYPE, "owner_user_id": null, "value": CATEGORY, "version": 1,
            "label": "Activity", "group_id": GROUP, "description": "A dated activity",
            "content_schema": {"type":"object"}, "analytics_definition": {}, "ui_hint": {},
            "state": "active", "created_at": "2026-12-07T00:00:00Z"
        }])
    }

    pub async fn query(&self, tenant: Uuid, input: Query, allowed_links: &[Uuid]) -> Result<Value> {
        let limit = input.limit.unwrap_or(30);
        if !(1..=100).contains(&limit) || input.search.as_ref().is_some_and(|term| term.len() > 500)
        {
            return Err(invalid("invalid Timeline page size or search term"));
        }
        if let Some(start) = input.start_at {
            checked_times(start, input.end_at)?;
        }
        if input.source.as_ref().is_some_and(|source| {
            source != MODULE && source != crate::meetings::MODULE && crate::connections::Provider::for_module(source).is_none()
        }) {
            return Err(invalid("unknown Timeline source"));
        }
        if !scope_filter(
            input.group_id,
            input.group_value.as_deref(),
            input.event_type_id,
            input.event_type_value.as_deref(),
        ) || input
            .record_state
            .as_deref()
            .is_some_and(|state| state != "active")
        {
            return Ok(json!({ "events": [], "next_cursor": null }));
        }
        let (before, before_id) = input
            .cursor
            .as_deref()
            .map(decode_cursor)
            .transpose()?
            .map_or((None, None), |(time, id)| (Some(time), Some(id)));
        let scope = self.scope(tenant).await?;
        let (tx, table) = read_table(&scope).await?;
        let mut rows = tx.query_all(stmt(
            format!("SELECT id, revision, created_at, updated_at, f_title, f_summary, f_occurred_at,
                f_ended_at, f_time_precision, f_source_timezone, f_content_json, f_input_link,
                f_source_module, f_source_record FROM {table} WHERE {VISIBLE}
                AND ($4::timestamptz IS NULL OR f_occurred_at >= $4)
                AND ($5::timestamptz IS NULL OR f_occurred_at < $5)
                AND ($6::timestamptz IS NULL OR (f_occurred_at, id) < ($6, $7::uuid))
                AND ($8::text IS NULL OR strpos(lower(concat_ws(' ', f_title, f_summary, f_content_json)), lower($8)) > 0)
                AND (NOT $9::bool OR f_content_json::jsonb ? 'amount')
                AND ($10::text IS NULL OR lower(f_content_json::jsonb ->> 'merchant') = lower($10))
                AND ($11::text IS NULL OR lower(f_content_json::jsonb ->> 'category') = lower($11))
                AND ($12::text IS NULL OR COALESCE(f_source_module, 'timeline') = $12)
                ORDER BY f_occurred_at DESC, id DESC LIMIT $13"),
            [
                tenant.into(), scope.instance_id().into(), json!(allowed_links).into(),
                input.start_at.into(), input.end_at.into(), before.into(), before_id.into(),
                input.search.into(), input.spending_only.unwrap_or(false).into(), input.merchant.into(),
                input.category.into(), input.source.into(), (i64::from(limit) + 1).into(),
            ],
        )).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        let has_next = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let mut next_cursor = None;
        if has_next && let Some(row) = rows.last() {
            next_cursor = Some(encode_cursor(
                column(row, "f_occurred_at")?,
                column(row, "id")?,
            ));
        }
        let events = rows
            .iter()
            .map(|row| entry_from_row(tenant, row))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({ "events": events, "next_cursor": next_cursor }))
    }

    pub async fn days(
        &self,
        tenant: Uuid,
        input: DaysQuery,
        allowed_links: &[Uuid],
    ) -> Result<Value> {
        if input.start_at >= input.end_at
            || input.end_at - input.start_at > Duration::days(367)
            || input.timezone.len() > 64
        {
            return Err(invalid("invalid Timeline day range or timezone"));
        }
        if !scope_filter(None, input.group_value.as_deref(), None, None) {
            return Ok(json!({ "revision": 0, "days": [] }));
        }
        let scope = self.scope(tenant).await?;
        let (tx, table) = read_table(&scope).await?;
        if tx
            .query_one(stmt(
                "SELECT name FROM pg_timezone_names WHERE name = $1",
                [input.timezone.clone().into()],
            ))
            .await
            .map_err(backend)?
            .is_none()
        {
            return Err(invalid("unknown Timeline timezone"));
        }
        let rows = tx
            .query_all(stmt(
                format!(
                    "SELECT days.*, COALESCE((extract(epoch FROM latest.recorded_at) * 1000000)::bigint, 0) AS global_revision
                     FROM (SELECT 1) base
                     LEFT JOIN (
                         SELECT recorded_at FROM vox_storage.changes
                         WHERE tenant_id = $1 AND instance_id = $2 AND recorded_at IS NOT NULL
                         ORDER BY recorded_at DESC LIMIT 1
                     ) latest ON true
                     LEFT JOIN (
                         SELECT (f_occurred_at AT TIME ZONE $6)::date::text AS day, count(*) AS count,
                                md5(string_agg(id::text || ':' || revision::text, ',' ORDER BY id)) AS rev
                         FROM {table} WHERE {VISIBLE} AND f_occurred_at >= $4 AND f_occurred_at < $5
                         GROUP BY 1
                     ) days ON true ORDER BY days.day"
                ),
                [
                    tenant.into(),
                    scope.instance_id().into(),
                    json!(allowed_links).into(),
                    input.start_at.into(),
                    input.end_at.into(),
                    input.timezone.into(),
                ],
            ))
            .await
            .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        let revision: i64 = column(
            rows.first().ok_or(StorageError::Backend)?,
            "global_revision",
        )?;
        let mut days = Vec::with_capacity(rows.len());
        for row in &rows {
            let Some(day) = column::<Option<String>>(row, "day")? else {
                continue;
            };
            let count: i64 = column(row, "count")?;
            let rev: String = column(row, "rev")?;
            days.push(json!({ "day": day, "count": count, "rev": rev,
                "categories": [{ "category": CATEGORY, "count": count }] }));
        }
        Ok(json!({ "revision": revision, "days": days }))
    }

    pub async fn counts(
        &self,
        tenant: Uuid,
        input: DaysQuery,
        allowed_links: &[Uuid],
    ) -> Result<Value> {
        let summary = self.days(tenant, input, allowed_links).await?;
        let rows = summary["days"].as_array().ok_or(StorageError::Backend)?;
        Ok(json!(
            rows.iter()
                .map(|row| {
                    json!({ "day": row["day"], "category": CATEGORY, "count": row["count"] })
                })
                .collect::<Vec<_>>()
        ))
    }

    pub async fn create(&self, tenant: Uuid, input: CreateEvent) -> Result<Value> {
        if !scope_filter(
            input.group_id,
            input.group_value.as_deref(),
            input.event_type_id,
            input.event_type_value.as_deref(),
        ) {
            return Err(StorageError::NotFound);
        }
        if input
            .evidence
            .iter()
            .any(|item| item.source_type != "manual" || item.observation_metadata != empty_object())
            || input.confidence.is_some_and(|value| value != 1.0)
            || input.dedupe_key.is_some()
        {
            return Err(invalid("manual entries cannot supply provenance"));
        }
        if !input.content.is_object() || input.content.to_string().len() > 32_768 {
            return Err(invalid("Timeline content must be a bounded object"));
        }
        let precision = input.time_precision.as_deref().unwrap_or("second");
        if !matches!(
            precision,
            "second" | "minute" | "hour" | "day" | "month" | "year"
        ) {
            return Err(invalid("invalid Timeline time precision"));
        }
        checked_times(input.occurred_at, input.ended_at)?;
        let scope = self.scope(tenant).await?;
        let receipt = scope
            .create(
                RESOURCE,
                Create {
                    operation_id: Uuid::new_v4(),
                    schema_version: SCHEMA_VERSION,
                    data: data(json!({
                        "title": validated_title(&input.title)?, "summary": input.summary,
                        "occurred_at": input.occurred_at, "ended_at": input.ended_at,
                        "time_precision": precision, "source_timezone": input.source_timezone,
                        "content_json": input.content.to_string(),
                    }))?,
                },
            )
            .await?;
        let record = scope
            .get(RESOURCE, receipt.source.record_id)
            .await?
            .ok_or(StorageError::NotFound)?;
        entry(
            tenant,
            receipt.source.record_id,
            receipt.revision,
            record.created_at,
            record.updated_at,
            record.data,
        )
    }

    pub async fn update(&self, tenant: Uuid, id: Uuid, input: UpdateEvent) -> Result<()> {
        let scope = self.scope(tenant).await?;
        let mut record = scope
            .get(RESOURCE, id)
            .await?
            .ok_or(StorageError::NotFound)?;
        if record
            .data
            .get("input_link")
            .is_some_and(|value| !value.is_null())
        {
            return Err(StorageError::Denied);
        }
        if let Some(title) = input.title {
            record
                .data
                .insert("title".into(), validated_title(&title)?.into());
        }
        if let Some(summary) = input.summary {
            record.data.insert("summary".into(), json!(summary));
        }
        if let Some(start) = input.occurred_at {
            record.data.insert("occurred_at".into(), json!(start));
        }
        if let Some(end) = input.ended_at {
            record.data.insert("ended_at".into(), json!(end));
        }
        if let Some(fields) = input.content_fields {
            let current = record.data.get("content_json").and_then(Value::as_str)
                .ok_or(StorageError::Backend)?;
            let mut content: serde_json::Map<String, Value> =
                serde_json::from_str(current).map_err(|_| StorageError::Backend)?;
            for (name, value) in fields {
                if value.is_null() {
                    content.remove(&name);
                } else {
                    content.insert(name, value);
                }
            }
            let encoded = Value::Object(content).to_string();
            if encoded.len() > 32_768 {
                return Err(invalid("Timeline content must be a bounded object"));
            }
            record.data.insert("content_json".into(), encoded.into());
        }
        checked_times(
            stored_time(&record.data, "occurred_at")?.ok_or(StorageError::Backend)?,
            stored_time(&record.data, "ended_at")?,
        )?;
        scope
            .update(
                RESOURCE,
                id,
                Update {
                    operation_id: Uuid::new_v4(),
                    schema_version: record.schema_version,
                    expected_revision: record.receipt.revision,
                    data: record.data,
                },
            )
            .await?;
        Ok(())
    }

    pub async fn delete(&self, tenant: Uuid, id: Uuid, allowed_links: &[Uuid]) -> Result<()> {
        let scope = self.scope(tenant).await?;
        let record = scope
            .get(RESOURCE, id)
            .await?
            .ok_or(StorageError::NotFound)?;
        if record.data.get("source_withdrawn") == Some(&Value::Bool(true)) {
            return Err(StorageError::NotFound);
        }
        if let Some(link) = record.data.get("input_link").and_then(Value::as_str) {
            let link = link.parse::<Uuid>().map_err(|_| StorageError::Backend)?;
            if !allowed_links.contains(&link) {
                return Err(StorageError::NotFound);
            }
        }
        scope
            .delete(
                RESOURCE,
                id,
                Delete {
                    operation_id: Uuid::new_v4(),
                    expected_revision: record.receipt.revision,
                },
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn receive_activity(
        &self,
        projection: crate::module_links::Projection<'_>,
    ) -> Result<()> {
        let (source, activity) = match projection.change {
            ActivityChange::Upsert(record) => (record.receipt, Some(record.data)),
            ActivityChange::Withdraw(receipt) => (receipt, None),
        };
        let scope = self.scope(projection.tenant).await?;
        let link = projection.link_id;
        let source_module = projection.source_module;
        let reference = &source.source;
        let provider_key = format!(
            "{link}:{}:{}:{}",
            reference.instance_id, reference.resource, reference.record_id
        );
        let Some(mut metadata) = activity else {
            return scope
                .withdraw_timeline_projection(provider_key, source.revision)
                .await;
        };
        let title = metadata
            .remove("title")
            .ok_or_else(|| invalid("activity title is required"))?;
        let title = title
            .as_str()
            .ok_or_else(|| invalid("activity title is required"))?;
        let occurred_at: DateTime<Utc> = metadata
            .remove("occurred_at")
            .as_ref()
            .and_then(Value::as_str)
            .and_then(|time| time.parse().ok())
            .ok_or_else(|| invalid("activity timestamp is invalid"))?;
        let ended_at = (source_module == crate::meetings::MODULE)
            .then(|| metadata.get("duration_seconds").and_then(Value::as_i64))
            .flatten()
            .and_then(|seconds| occurred_at.checked_add_signed(Duration::seconds(seconds)))
            .or_else(|| {
                if source_module != crate::connections::Provider::PlayStation.module() {
                    return None;
                }
                metadata.get("ended_at")?.as_str()?.parse().ok()
            });
        checked_times(occurred_at, ended_at)?;
        let summary = metadata
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                let repo = metadata.get("repository")?.as_str()?;
                let additions = metadata.get("additions")?.as_str()?;
                let deletions = metadata.get("deletions")?.as_str()?;
                let mut summary = format!("{repo} · +{additions} / −{deletions}");
                if let Some(comments) = metadata.get("comment_count").and_then(Value::as_str) {
                    summary.push_str(&format!(" · {comments} comments"));
                }
                Some(summary)
            });
        let result = scope.upsert(RESOURCE, Upsert {
            schema_version: SCHEMA_VERSION,
            provider_key,
            order: SourceOrder::Revision(source.revision),
            data: data(json!({
                "title": validated_title(title)?, "occurred_at": occurred_at, "time_precision": "second",
                "summary": summary, "ended_at": ended_at, "content_json": json!(metadata).to_string(),
                "input_link": link, "source_module": source_module,
                "source_instance": reference.instance_id, "source_record": reference.record_id,
            }))?,
        }).await;
        match result {
            Ok(_) | Err(StorageError::Deleted | StorageError::StaleSync) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn data(value: Value) -> Result<Data> {
    value.as_object().cloned().ok_or(StorageError::Backend)
}

fn stored_time(data: &Data, key: &str) -> Result<Option<DateTime<Utc>>> {
    data.get(key)
        .and_then(Value::as_str)
        .map(|time| time.parse().map_err(|_| StorageError::Backend))
        .transpose()
}

fn entry_from_row(tenant: Uuid, row: &QueryResult) -> Result<Value> {
    let fields = data(json!({
        "title": column::<String>(row, "f_title")?,
        "summary": column::<Option<String>>(row, "f_summary")?,
        "occurred_at": column::<DateTime<Utc>>(row, "f_occurred_at")?,
        "ended_at": column::<Option<DateTime<Utc>>>(row, "f_ended_at")?,
        "time_precision": column::<String>(row, "f_time_precision")?,
        "source_timezone": column::<Option<String>>(row, "f_source_timezone")?,
        "content_json": column::<String>(row, "f_content_json")?,
        "input_link": column::<Option<Uuid>>(row, "f_input_link")?,
        "source_module": column::<Option<String>>(row, "f_source_module")?,
        "source_record": column::<Option<Uuid>>(row, "f_source_record")?,
    }))?;
    entry(
        tenant,
        column(row, "id")?,
        column(row, "revision")?,
        column(row, "created_at")?,
        column(row, "updated_at")?,
        fields,
    )
}

fn entry(
    tenant: Uuid,
    id: Uuid,
    revision: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    fields: Data,
) -> Result<Value> {
    let content = fields
        .get("content_json")
        .and_then(Value::as_str)
        .ok_or(StorageError::Backend)?;
    let content: Value = serde_json::from_str(content).map_err(|_| StorageError::Backend)?;
    let source = fields
        .get("source_module")
        .and_then(Value::as_str)
        .unwrap_or("manual");
    Ok(json!({
        "event": {
            "id": id, "user_id": tenant, "event_type_id": EVENT_TYPE, "group_id": GROUP,
            "title": fields.get("title"), "summary": fields.get("summary"), "occurred_at": fields.get("occurred_at"),
            "ended_at": fields.get("ended_at"), "time_precision": fields.get("time_precision"),
            "source_timezone": fields.get("source_timezone"), "content": content, "record_state": "active",
            "confidence": 1.0, "dedupe_key": null, "revision": revision,
            "created_at": created_at, "updated_at": updated_at,
        },
        "evidence": [{
            "id": id, "timeline_event_id": id, "user_id": tenant, "source_record_id": fields.get("source_record"),
            "source_attachment_id": null, "source_type": source, "source_id": fields.get("source_record"),
            "raw_reference": null, "observation_metadata": {}, "created_at": created_at,
        }],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_owns_a_resource_for_projected_and_manual_events() {
        let manifest = manifest();
        assert_eq!(manifest.module, "timeline");
        let [events] = manifest.resources.as_slice() else {
            panic!("expected one Timeline resource");
        };
        assert!(events.provider_keys);
        assert!(events.fields.contains_key("input_link"));
        assert!(events.fields.contains_key("source_record"));
        manifest.validate().unwrap();
    }

    #[test]
    fn query_cursor_round_trips_and_rejects_bad_input() {
        let id = Uuid::new_v4();
        let time = Utc::now();
        let cursor = encode_cursor(time, id);
        assert_eq!(decode_cursor(&cursor).unwrap(), (time, id));
        assert!(decode_cursor("nonsense").is_err());
        assert!(decode_cursor(&"x".repeat(256)).is_err());
    }

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn timeline_uses_owned_storage_and_hides_revoked_source_projections() {
        let storage = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Timeline::initialize(&storage).await.unwrap();
        let timeline = Timeline::new(&storage);
        let tenant = Uuid::new_v4();
        let stranger = Uuid::new_v4();
        let link = Uuid::new_v4();
        let occurred_at = "2026-12-07T20:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let manual = timeline
            .create(
                tenant,
                serde_json::from_value(json!({
                    "title": "Manual event", "occurred_at": occurred_at,
                    "ended_at": "2026-12-07T21:00:00Z", "summary": "Original notes",
                    "content": {"category":"dinner", "amount":12.50},
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let manual_id: Uuid = serde_json::from_value(manual["event"]["id"].clone()).unwrap();
        let source = vox_connections::Receipt {
            source: vox_connections::SourceRef {
                instance_id: Uuid::new_v4(),
                resource: "activity".into(),
                record_id: Uuid::new_v4(),
            },
            revision: 1,
        };
        for _ in 0..2 {
            timeline
                .receive_activity(crate::module_links::Projection {
                    tenant,
                    link_id: link,
                    source_module: "connector_fixture",
                    change: ActivityChange::Upsert(vox_connections::ProjectedRecord {
                        receipt: source.clone(),
                        data: data(json!({
                        "title": "Projected event", "occurred_at": occurred_at,
                        "description": "Source notes",
                        }))
                        .unwrap(),
                    }),
                })
                .await
                .unwrap();
        }
        let result = timeline
            .query(
                tenant,
                Query {
                    limit: Some(1),
                    ..Query::default()
                },
                &[link],
            )
            .await
            .unwrap();
        let cursor = result["next_cursor"].as_str().unwrap();
        let page = timeline
            .query(
                tenant,
                Query {
                    cursor: Some(cursor.into()),
                    ..Query::default()
                },
                &[link],
            )
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_ne!(
            result["events"][0]["event"]["id"],
            page["events"][0]["event"]["id"]
        );
        let projected = [result["events"][0].clone(), page["events"][0].clone()]
            .into_iter()
            .find(|entry| entry["event"]["title"] == "Projected event")
            .unwrap();
        assert_eq!(projected["event"]["summary"], "Source notes");
        assert_eq!(projected["event"]["content"]["description"], "Source notes");
        let summaries = || DaysQuery {
            start_at: occurred_at - Duration::hours(23),
            end_at: occurred_at + Duration::seconds(1),
            timezone: "Asia/Kolkata".into(),
            group_value: None,
        };
        let day = timeline.days(tenant, summaries(), &[link]).await.unwrap();
        assert_eq!(day["days"][0]["count"], 2);
        assert_eq!(day["days"][0]["day"], "2026-12-08");
        let revoked = timeline.days(tenant, summaries(), &[]).await.unwrap();
        assert_eq!(revoked["days"][0]["count"], 1);
        assert_ne!(day["days"][0]["rev"], revoked["days"][0]["rev"]);
        let other = timeline
            .query(stranger, Query::default(), &[link])
            .await
            .unwrap();
        assert_eq!(other["events"], json!([]));
        timeline
            .update(
                tenant,
                manual_id,
                serde_json::from_value(json!({
                    "summary": null, "ended_at": null,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let manual = timeline
            .query(
                tenant,
                Query {
                    spending_only: Some(true),
                    category: Some("dinner".into()),
                    ..Query::default()
                },
                &[],
            )
            .await
            .unwrap();
        assert_eq!(manual["events"][0]["event"]["id"], manual_id.to_string());
        assert!(manual["events"][0]["event"]["summary"].is_null());
        assert!(manual["events"][0]["event"]["ended_at"].is_null());
        timeline.delete(tenant, manual_id, &[]).await.unwrap();
        assert_eq!(
            timeline.query(tenant, Query::default(), &[]).await.unwrap()["events"],
            json!([])
        );
    }
}
