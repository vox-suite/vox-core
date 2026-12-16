//! Account-owned tasks. Unaccepted suggestions expire at read and transition time.
use crate::{ScopedStorage, StorageHost, backend, column, stmt};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, TransactionTrait, sqlx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, Field, FieldType, FunctionOperation, Manifest, ModelAccess, ModuleFunction,
    ModuleKind, ModuleSpec, RegisteredFunction, Resource, Result, SourceOrder, Storage,
    StorageAccess, StorageError, Update, Upsert,
};

#[derive(Clone, Copy)]
pub enum SuggestionSource {
    Chat,
    Voice,
    DayEvent,
}
impl SuggestionSource {
    fn origin(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Voice => "voice",
            Self::DayEvent => "day_event",
        }
    }
}

pub const MODULE: &str = "tasks";
const RESOURCE: &str = "items";
pub struct Manage;
impl ModuleFunction for Manage {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "manage_tasks",
        label: "Manage tasks",
        icon: "list-checks",
        purpose: "List tasks, suggest a task or confirm an explicitly requested suggestion",
        operation: FunctionOperation::Import,
        resource: Some(RESOURCE),
        input_schema: "tasks.command.v1",
        output_schema: "tasks.result.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::SelectedAccount,
    };
}
static FUNCTIONS: [RegisteredFunction; 1] = [RegisteredFunction::new(&Manage)];
pub fn spec() -> ModuleSpec {
    let fields = ["title", "state", "due", "origin", "meeting", "estimate"]
        .into_iter()
        .map(|n| {
            (
                n.into(),
                Field {
                    kind: if n == "due" {
                        FieldType::Instant
                    } else {
                        FieldType::Text
                    },
                    required: true,
                    nullable: false,
                    meaning: None,
                    choices: vec![],
                    fields: None,
                    items: None,
                },
            )
        })
        .collect();
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![Resource {
                name: RESOURCE.into(),
                version: 1,
                provider_keys: true,
                fields,
            }],
        },
        "Tasks",
        "Review suggestions and manage confirmed tasks",
        ModuleKind::Module,
    );
    spec.storage.push(StorageAccess {
        resource: RESOURCE.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Store personal tasks and meeting follow-ups",
    });
    spec.functions = &FUNCTIONS;
    spec
}

#[derive(Serialize, Debug)]
pub struct Task {
    pub schema_version: u8,
    pub assignee: &'static str,
    pub id: Uuid,
    pub title: String,
    pub state: String,
    pub due: DateTime<Utc>,
    pub estimated: bool,
    pub origin: String,
    pub meeting_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub title: String,
    pub due: DateTime<Utc>,
    pub request_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub state: String,
}
pub struct Tasks<'a>(&'a StorageHost);
fn effective(state: &str, due: DateTime<Utc>, now: DateTime<Utc>) -> &str {
    if state == "suggested" && due <= now {
        "expired"
    } else {
        state
    }
}
fn transition(current: &str, next: &str) -> Result<()> {
    if matches!(
        (current, next),
        ("suggested", "confirmed" | "dismissed") | ("confirmed", "done") | ("done", "confirmed")
    ) {
        Ok(())
    } else {
        Err(StorageError::Conflict)
    }
}
impl ScopedStorage {
    async fn task_rows(&self) -> Result<Vec<sqlx::postgres::PgRow>> {
        let pool = self.db.get_postgres_connection_pool();
        let query = || {
            sqlx::query("SELECT * FROM vox_storage.list_tasks($1, $2, $3)")
                .bind(self.tenant)
                .bind(self.instance_id())
                .bind(self.generation)
        };
        // Avoid a separate network ping on idle connections. Only retry a failed
        // transport on this read-only operation, through the normal checked pool.
        let result = if let Some(mut conn) = pool.try_acquire() {
            match query().fetch_all(&mut *conn).await {
                Err(sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_)) => {
                    conn.close_on_drop();
                    drop(conn);
                    query().fetch_all(pool).await
                }
                result => result,
            }
        } else {
            query().fetch_all(pool).await
        };
        result.map_err(|_| StorageError::Backend)
    }
}

/// An account-bound routing hint. Each read still checks the live binding and grants.
#[derive(Clone)]
pub struct TaskReader(ScopedStorage);

impl TaskReader {
    pub fn tenant(&self) -> Uuid {
        self.0.tenant
    }

    pub async fn list(&self) -> Result<Vec<Task>> {
        Tasks::list_scoped(&self.0).await
    }
}

impl<'a> Tasks<'a> {
    pub(crate) fn from_host(host: &'a StorageHost) -> Self {
        Self(host)
    }
    pub async fn initialize(storage: &StorageHost) -> Result<()> {
        storage.provision(&spec().manifest()).await
    }
    async fn scope(&self, tenant: Uuid) -> Result<ScopedStorage> {
        crate::modules::spec(MODULE)
            .ok_or(StorageError::NotFound)?
            .function::<Manage>()?;
        if let Some(s) = self
            .0
            .active_module_scope(&self.0.admin, tenant, MODULE)
            .await?
        {
            return Ok(s);
        }
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            [format!("tasks:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        let s = match self.0.active_module_scope(&tx, tenant, MODULE).await? {
            Some(s) => s,
            None => {
                self.0
                    .grant_installed_module_in(&tx, tenant, MODULE)
                    .await?
            }
        };
        tx.commit().await.map_err(backend)?;
        Ok(s)
    }
    pub async fn reader(&self, tenant: Uuid) -> Result<TaskReader> {
        self.scope(tenant).await.map(TaskReader)
    }

    pub async fn list(&self, tenant: Uuid) -> Result<Vec<Task>> {
        let scope = self.scope(tenant).await?;
        Self::list_scoped(&scope).await
    }

    async fn list_scoped(scope: &ScopedStorage) -> Result<Vec<Task>> {
        let spec = crate::modules::spec(MODULE).ok_or(StorageError::NotFound)?;
        if scope.module != MODULE
            || !spec
                .storage
                .iter()
                .any(|grant| grant.resource == RESOURCE && grant.read)
        {
            return Err(StorageError::Denied);
        }
        let rows = scope.task_rows().await?;
        let now = Utc::now();
        rows.into_iter()
            .map(|row| {
                let r = &sea_orm::QueryResult::from(row);
                let id = column::<Option<Uuid>>(r, "id")?.ok_or(StorageError::Denied)?;
                let due = column(r, "f_due")?;
                Ok(Task {
                    schema_version: 2,
                    assignee: "me",
                    id,
                    title: column(r, "f_title")?,
                    state: effective(&column::<String>(r, "f_state")?, due, now).into(),
                    due,
                    estimated: column::<String>(r, "f_estimate")? == "yes",
                    origin: column(r, "f_origin")?,
                    meeting_id: column::<String>(r, "f_meeting")?.parse().ok(),
                })
            })
            .collect()
    }
    async fn put(
        &self,
        tenant: Uuid,
        key: String,
        title: &str,
        due: DateTime<Utc>,
        origin: &str,
        meeting: Option<Uuid>,
        estimated: bool,
    ) -> Result<()> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 500 || title.chars().any(char::is_control) {
            return Err(StorageError::Invalid("invalid task title".into()));
        }
        let data = json!({
            "title": title,
            "state": if origin == "manual" { "confirmed" } else { "suggested" },
            "due": due.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "origin": origin,
            "meeting": meeting.map(|id| id.to_string()).unwrap_or_default(),
            "estimate": if estimated { "yes" } else { "no" },
        });
        let saved = self
            .scope(tenant)
            .await?
            .upsert(
                RESOURCE,
                Upsert {
                    schema_version: 1,
                    provider_key: key,
                    order: SourceOrder::Revision(1),
                    data: data.as_object().unwrap().clone(),
                },
            )
            .await;
        // Replaying a capture must never replace a user's later decision.
        if meeting.is_some() && matches!(saved, Err(StorageError::StaleSync)) {
            return Ok(());
        }
        saved?;
        Ok(())
    }
    pub async fn create(&self, tenant: Uuid, c: Create) -> Result<()> {
        self.put(
            tenant,
            format!("manual:{}", c.request_id),
            &c.title,
            c.due,
            "manual",
            None,
            false,
        )
        .await
    }
    pub async fn suggest(
        &self,
        tenant: Uuid,
        title: &str,
        due: Option<DateTime<Utc>>,
        source: SuggestionSource,
    ) -> Result<()> {
        let date = due.unwrap_or_else(|| Utc::now() + Duration::days(7));
        if date <= Utc::now() {
            return Err(StorageError::Invalid(
                "deadline must be in the future".into(),
            ));
        }
        self.put(
            tenant,
            format!("agent:{}", Uuid::new_v4()),
            title,
            date,
            source.origin(),
            None,
            due.is_none(),
        )
        .await
    }
    pub async fn change(&self, tenant: Uuid, id: Uuid, next: &str) -> Result<()> {
        let scope = self.scope(tenant).await?;
        let mut row = scope
            .get(RESOURCE, id)
            .await?
            .ok_or(StorageError::NotFound)?;
        let due: DateTime<Utc> =
            serde_json::from_value(row.data["due"].clone()).map_err(|_| StorageError::Backend)?;
        let current = effective(
            row.data["state"].as_str().ok_or(StorageError::Backend)?,
            due,
            Utc::now(),
        );
        if current == next {
            return Ok(());
        }
        transition(current, next)?;
        row.data.insert("state".into(), json!(next));
        scope
            .update(
                RESOURCE,
                id,
                Update {
                    operation_id: Uuid::new_v4(),
                    expected_revision: row.receipt.revision,
                    schema_version: 1,
                    data: row.data,
                },
            )
            .await?;
        Ok(())
    }
    pub(crate) async fn follow_up(&self, tenant: Uuid, m: &Value) -> Result<()> {
        self.import_actions(tenant, m, false).await
    }

    /// Historical review is opt-in and only reads this account's stored recap.
    pub async fn import_meeting(
        &self,
        tenant: Uuid,
        id: Uuid,
        include_unknown: bool,
    ) -> Result<()> {
        let snapshot = crate::meetings::Meetings(self.0).get(tenant, id).await?;
        self.import_actions(tenant, &snapshot, include_unknown)
            .await
    }

    async fn import_actions(&self, tenant: Uuid, m: &Value, include_unknown: bool) -> Result<()> {
        let analysis = &m["analysis"];
        if analysis["stale"] != false {
            return Ok(());
        }
        let Some(actions) = analysis
            .pointer("/response/analysis/actions")
            .and_then(Value::as_array)
        else {
            return Ok(());
        };
        let Some(id) = m["id"].as_str().and_then(|x| x.parse::<Uuid>().ok()) else {
            return Ok(());
        };
        let Some(start) = m["created_ms"]
            .as_i64()
            .and_then(DateTime::from_timestamp_millis)
        else {
            return Ok(());
        };
        for (i, a) in actions.iter().take(50).enumerate() {
            let personal = analysis["debrief"]["schema_version"] == 3
                && analysis["debrief"]["personal_turn_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&a["evidence_ids"][0]));
            let origin = match a["owner"].as_str() {
                Some("unknown") if personal => "meeting",
                Some("me") => "meeting",
                Some("unknown") if include_unknown => "meeting_unassigned",
                _ => continue,
            };
            if a["evidence_ids"].as_array().is_none_or(Vec::is_empty) {
                continue;
            }
            let (Some(key), Some(title)) =
                (analysis["action_keys"][i].as_str(), a["title"].as_str())
            else {
                continue;
            };
            if key.len() > 128
                || key.is_empty()
                || title.trim().is_empty()
                || title.chars().count() > 500
                || title.chars().any(char::is_control)
            {
                continue;
            }
            let due = a["due_at"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok());
            let Some(deadline) = due.or_else(|| start.checked_add_signed(Duration::days(7))) else {
                continue;
            };
            self.put(
                tenant,
                format!("meeting:{id}:{key}"),
                title,
                deadline,
                origin,
                Some(id),
                due.is_none(),
            )
            .await?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_unconfirmed_expire() {
        let now = Utc::now();
        assert_eq!(effective("suggested", now, now), "expired");
        assert_eq!(effective("confirmed", now, now), "confirmed");
        assert!(transition("expired", "confirmed").is_err());
        assert!(transition("suggested", "done").is_err());
    }
    #[tokio::test]
    #[ignore = "isolated Postgres"]
    async fn meeting_replays_preserve_confirmation() {
        let db = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Tasks::initialize(&db).await.unwrap();
        let tasks = Tasks(&db);
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let now = Utc::now();
        let m = json!({"id":Uuid::new_v4(),"created_ms":now.timestamp_millis(),"analysis":{"stale":false,"action_keys":["a","b"],"response":{"analysis":{"actions":[{"owner":"me","title":"Send proposal","evidence_ids":["mic1"]},{"owner":"other","title":"Ignore","evidence_ids":["mic2"]}]}}}});
        tasks.follow_up(owner, &m).await.unwrap();
        let first = tasks.list(owner).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].due.timestamp_millis(),
            (now + Duration::days(7)).timestamp_millis()
        );
        assert!(tasks.change(other, first[0].id, "confirmed").await.is_err());
        tasks.change(owner, first[0].id, "confirmed").await.unwrap();
        tasks.follow_up(owner, &m).await.unwrap();
        let after = tasks.list(owner).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].state, "confirmed");
        let mut review = m.clone();
        review["analysis"]["response"]["analysis"]["actions"][1]["owner"] = json!("unknown");
        tasks.follow_up(owner, &review).await.unwrap();
        assert_eq!(tasks.list(owner).await.unwrap().len(), 1);
        for _ in 0..2 {
            tasks.import_actions(owner, &review, true).await.unwrap();
        }
        let reviewed = tasks.list(owner).await.unwrap();
        assert_eq!(reviewed.len(), 2);
        assert!(
            reviewed
                .iter()
                .any(|t| t.state == "suggested" && t.origin == "meeting_unassigned")
        );
    }
    #[tokio::test]
    #[ignore = "isolated Postgres"]
    async fn task_list_checks_live_grants_and_account_scope() {
        let db = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Tasks::initialize(&db).await.unwrap();
        let tasks = Tasks(&db);
        let owner = Uuid::new_v4();
        let scope = tasks.scope(owner).await.unwrap();
        assert!(tasks.list(owner).await.unwrap().is_empty());
        let now = DateTime::from_timestamp(1_800_000_000, 123_456_789).unwrap();
        for days in [3, 1] {
            tasks
                .create(
                    owner,
                    Create {
                        title: format!("Day {days}"),
                        due: now + Duration::days(days),
                        request_id: Uuid::new_v4(),
                    },
                )
                .await
                .unwrap();
        }
        let rows = tasks.list(owner).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "Day 1");
        assert_eq!(rows[0].due.timestamp_subsec_nanos(), 123_456_000);
        assert!(tasks.list(Uuid::new_v4()).await.unwrap().is_empty());
        db.revoke(owner, scope.instance_id()).await.unwrap();
        assert!(matches!(
            Tasks::list_scoped(&scope).await,
            Err(StorageError::Denied)
        ));

        let write_only = Uuid::new_v4();
        db.grant(
            write_only,
            MODULE,
            &[crate::Grant {
                resource: RESOURCE.into(),
                read: false,
                write: true,
                delete: false,
            }],
        )
        .await
        .unwrap();
        assert!(matches!(
            tasks.list(write_only).await,
            Err(StorageError::Denied)
        ));
    }
}
