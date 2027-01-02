//! Account-owned tasks. Unaccepted suggestions expire at read and transition time.
pub(crate) mod effort;
pub(crate) mod plans;
use crate::{ScopedStorage, StorageHost, backend, column, stmt};
use chrono::{DateTime, Duration, Utc};
use plans::{Checklist, Subtask};
use sea_orm::{ConnectionTrait, TransactionTrait};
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
    let fields = [
        "title",
        "description",
        "checklist",
        "state",
        "due",
        "origin",
        "meeting",
        "estimate",
    ]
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
                required: !matches!(n, "description" | "checklist"),
                nullable: matches!(n, "description" | "checklist"),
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
                version: 3,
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
    pub subtasks: Vec<Subtask>,
    pub remaining_minutes: Option<u16>,
    pub effort_sources: Option<Vec<String>>,
    #[serde(skip)]
    pub(crate) source_key: String,
    #[serde(skip)]
    pub(crate) fingerprint: String,
    pub assignee: &'static str,
    pub id: Uuid,
    pub title: String,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    pub state: String,
    pub due: DateTime<Utc>,
    pub estimated: bool,
    pub origin: String,
    pub meeting_id: Option<Uuid>,
}
impl Task {
    pub fn blueprint_version(&self) -> String {
        use sha2::{Digest, Sha256};
        let content = json!([
            self.title,
            self.description,
            self.state,
            self.due,
            self.subtasks
        ]);
        hex::encode(Sha256::digest(content.to_string().as_bytes()))
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub description: Option<String>,
    pub title: String,
    pub due: DateTime<Utc>,
    pub request_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    State(String),
    Description(String),
    FillDescription(String),
    AddSubtask(String),
    RemainingMinutes(Option<u16>),
    Subtask { id: Uuid, done: bool },
}

fn action_origin(analysis: &Value, a: &Value, include_unknown: bool) -> Option<&'static str> {
    let first = a["evidence_ids"].as_array()?.first()?.as_str()?;
    let personal = analysis["debrief"]["schema_version"] == 3
        && analysis["debrief"]["personal_turn_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|v| v == first));
    match a["owner"].as_str() {
        Some("unknown") if personal => Some("meeting"),
        Some("me") => Some("meeting"),
        Some("unknown") if include_unknown => Some("meeting_unassigned"),
        _ => None,
    }
}
fn description(value: &str) -> Result<Option<&str>> {
    let value = value.trim();
    if value.chars().count() > 4000 || value.contains('\0') {
        return Err(StorageError::Invalid("invalid task description".into()));
    }
    Ok((!value.is_empty()).then_some(value))
}
fn useful_context<'a>(title: &str, text: Option<&'a str>) -> Option<&'a str> {
    let text = description(text?).ok()??;
    let normalize = |s: &str| s.trim().trim_end_matches(['.', '!', '?']).to_lowercase();
    let normalized = normalize(text);
    (!matches!(normalized.as_str(), "" | "n/a" | "none" | "unknown")
        && normalized != normalize(title))
    .then_some(text)
}

fn request_description(
    title: &str,
    details: Option<&str>,
    request: &str,
    source: SuggestionSource,
) -> String {
    if let Some(details) = useful_context(title, details) {
        return details.to_owned();
    }
    let origin = match source {
        SuggestionSource::Voice => "voice chat",
        SuggestionSource::Chat => "chat",
        SuggestionSource::DayEvent => "day review",
    };
    // Keep the fallback scoped to a short request, never a conversation history.
    if let Some(text) = useful_context(title, Some(request))
        .filter(|s| s.chars().count() <= 500 && s.lines().count() == 1)
    {
        return format!("Your request in {origin} was “{text}”");
    }
    format!("You asked Vox to remember this during your {origin}.")
}

fn meeting_description(meeting: &Value, action: &Value, title: &str) -> String {
    if let Some(notes) = useful_context(title, action["notes"].as_str()) {
        return notes.to_owned();
    }
    let analysis = &meeting["analysis"];
    let evidence = action["evidence_ids"].as_array();
    for path in ["/debrief/summary", "/response/analysis/overview"] {
        if let Some(lines) = analysis.pointer(path).and_then(Value::as_array) {
            for line in lines {
                if line["evidence_ids"].as_array().is_some_and(|ids| {
                    ids.iter()
                        .any(|id| id.is_string() && evidence.is_some_and(|refs| refs.contains(id)))
                }) && let Some(text) = useful_context(title, line["text"].as_str())
                {
                    return text.to_owned();
                }
            }
        }
    }
    let topic = meeting["display_title"]
        .as_str()
        .or_else(|| meeting["title"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 200 && !s.contains('\0'));
    match topic {
        Some(topic) => format!(
            "This follow-up came from “{topic}”. Open the meeting to review the discussion."
        ),
        None => "Open the linked meeting to review the discussion behind this follow-up.".into(),
    }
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
        let rows = scope
            .read_rows(
                MODULE,
                RESOURCE,
                stmt(
                    "SELECT * FROM vox_storage.list_tasks_v3($1,$2,$3)",
                    [
                        scope.tenant.into(),
                        scope.instance_id().into(),
                        scope.generation.into(),
                    ],
                ),
            )
            .await?;
        let now = Utc::now();
        rows.iter()
            .map(|r| {
                let id = column::<Option<Uuid>>(r, "id")?.ok_or(StorageError::Denied)?;
                let due = column(r, "f_due")?;
                let plan =
                    Checklist::decode(column::<Option<String>>(r, "f_checklist")?.as_deref())?;
                Ok(Task {
                    schema_version: 4,
                    source_key: column::<Option<String>>(r, "provider_key")?.unwrap_or_default(),
                    fingerprint: plan.fingerprint,
                    subtasks: plan.steps,
                    remaining_minutes: plan.remaining_minutes,
                    effort_sources: plan.effort_sources,
                    created_at: column(r, "created_at")?,
                    description: column(r, "f_description")?,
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
        details: Option<&str>,
        due: DateTime<Utc>,
        origin: &str,
        meeting: Option<Uuid>,
        estimated: bool,
        plan: Option<&Checklist>,
    ) -> Result<Option<Uuid>> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 500 || title.chars().any(char::is_control) {
            return Err(StorageError::Invalid("invalid task title".into()));
        }
        let data = json!({
            "title": title,
            "checklist": plan.map(Checklist::encode),
            "description": description(details.unwrap_or_default())?,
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
                    schema_version: 3,
                    provider_key: key,
                    order: SourceOrder::Revision(1),
                    data: data.as_object().unwrap().clone(),
                },
            )
            .await;
        // Replaying a capture must never replace a user's later decision.
        if meeting.is_some() && matches!(saved, Err(StorageError::StaleSync)) {
            return Ok(None);
        }
        Ok(Some(saved?.receipt.source.record_id))
    }
    pub async fn create(&self, tenant: Uuid, c: Create) -> Result<()> {
        self.create_with_id(tenant, c).await.map(|_| ())
    }
    pub async fn create_with_id(&self, tenant: Uuid, c: Create) -> Result<Uuid> {
        self.put(
            tenant,
            format!("manual:{}", c.request_id),
            &c.title,
            c.description.as_deref(),
            c.due,
            "manual",
            None,
            false,
            None,
        )
        .await?
        .ok_or(StorageError::Conflict)
    }
    pub(crate) async fn suggest(
        &self,
        tenant: Uuid,
        title: &str,
        details: Option<&str>,
        request: &str,
        due: Option<DateTime<Utc>>,
        source: SuggestionSource,
    ) -> Result<Option<Uuid>> {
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
            Some(&request_description(title, details, request, source)),
            date,
            source.origin(),
            None,
            due.is_none(),
            None,
        )
        .await
    }
    pub async fn change(&self, tenant: Uuid, id: Uuid, next: &str) -> Result<()> {
        self.apply_change(tenant, id, Change::State(next.into()))
            .await
    }
    pub async fn apply_change(&self, tenant: Uuid, id: Uuid, change: Change) -> Result<()> {
        self.apply_checked(tenant, id, change, None).await
    }
    pub async fn apply_checked(
        &self,
        tenant: Uuid,
        id: Uuid,
        change: Change,
        expected: Option<&str>,
    ) -> Result<()> {
        let scope = self.scope(tenant).await?;
        let mut row = scope
            .get(RESOURCE, id)
            .await?
            .ok_or(StorageError::NotFound)?;
        // Read after taking the revision used for the conditional write below.
        if let Some(expected) = expected {
            let task = Self::list_scoped(&scope)
                .await?
                .into_iter()
                .find(|t| t.id == id)
                .ok_or(StorageError::NotFound)?;
            if task.blueprint_version() != expected {
                return Err(StorageError::Conflict);
            }
        }
        if matches!(change, Change::Description(_) | Change::FillDescription(_)) {
            let mut plan = Checklist::decode(row.data.get("checklist").and_then(Value::as_str))?;
            if plan.invalidate_auto() {
                row.data.insert("checklist".into(), json!(plan.encode()));
            }
        }
        match change {
            edit @ (Change::RemainingMinutes(_)
            | Change::AddSubtask(_)
            | Change::Subtask { .. }) => {
                let mut plan =
                    Checklist::decode(row.data.get("checklist").and_then(Value::as_str))?;
                plan.edit(edit)?;
                row.data.insert("checklist".into(), json!(plan.encode()));
            }
            Change::State(next) => {
                let due: DateTime<Utc> = serde_json::from_value(row.data["due"].clone())
                    .map_err(|_| StorageError::Backend)?;
                let current = effective(
                    row.data["state"].as_str().ok_or(StorageError::Backend)?,
                    due,
                    Utc::now(),
                );
                if current == next {
                    return Ok(());
                }
                transition(current, &next)?;
                row.data.insert("state".into(), json!(next));
            }
            Change::FillDescription(text) => {
                if row
                    .data
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
                {
                    return Ok(());
                }
                let details = description(&text)?
                    .ok_or_else(|| StorageError::Invalid("empty task description".into()))?;
                row.data.insert("description".into(), json!(details));
            }
            Change::Description(text) => {
                row.data
                    .insert("description".into(), json!(description(&text)?));
            }
        }
        scope
            .update(
                RESOURCE,
                id,
                Update {
                    operation_id: Uuid::new_v4(),
                    expected_revision: row.receipt.revision,
                    schema_version: 3,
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
            let Some(origin) = action_origin(analysis, a, include_unknown) else {
                continue;
            };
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
                Some(&meeting_description(m, a, title)),
                deadline,
                origin,
                Some(id),
                due.is_none(),
                None,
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
    fn suggestions_keep_context_without_repeating_the_title() {
        let title = "Send the proposal";
        let request = "Please send the proposal to Priya for Friday’s review";
        for source in [SuggestionSource::Chat, SuggestionSource::Voice] {
            let details = "Include the cost breakdown Priya requested for Friday’s review.";
            assert_eq!(
                request_description(title, Some(details), request, source),
                details
            );
            for missing in [None, Some("  "), Some("SEND THE PROPOSAL."), Some("N/A")] {
                assert!(request_description(title, missing, request, source).contains("Priya"));
            }
            assert!(
                !request_description(title, None, "unrelated\nconversation", source)
                    .contains("unrelated")
            );
        }
    }

    #[test]
    fn follow_up_context_uses_only_matching_recap_evidence() {
        let meeting = json!({"title":"Budget review","analysis":{"debrief":{"summary":[
            {"text":"Unrelated roadmap.","evidence_ids":["other"]},
            {"text":"The client needs the itemized costs.","evidence_ids":["mic1"]}
        ]}}});
        let mut action = json!({"evidence_ids":["mic1"],"notes":"Send proposal"});
        assert_eq!(
            meeting_description(&meeting, &action, "Send proposal"),
            "The client needs the itemized costs."
        );
        action["evidence_ids"] = json!(["mic2"]);
        let details = meeting_description(&meeting, &action, "Send proposal");
        assert!(details.contains("Budget review"));
        assert!(!details.contains("costs"));
    }

    #[test]
    fn descriptions_and_legacy_commands() {
        assert_eq!(description("  ").unwrap(), None);
        assert_eq!(description("  one\ntwo ").unwrap(), Some("one\ntwo"));
        assert!(description(&"x".repeat(4001)).is_err());
        assert!(serde_json::from_value::<Change>(json!({"state":"done"})).is_ok());
        assert!(serde_json::from_value::<Change>(json!({"description":""})).is_ok());
        assert!(
            serde_json::from_value::<Change>(json!({"state":"done","description":"no"})).is_err()
        );
    }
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
        let m = json!({"id":Uuid::new_v4(),"created_ms":now.timestamp_millis(),"analysis":{"stale":false,"action_keys":["a","b"],"response":{"analysis":{"actions":[{"owner":"me","title":"Send proposal","notes":"  Include costs.  ","evidence_ids":["mic1"]},{"owner":"other","title":"Ignore","evidence_ids":["mic2"]}]}}}});
        let sources = plans::meeting_sources(
            serde_json::from_value(m["id"].clone()).unwrap(),
            &m["analysis"],
        );
        assert_eq!(sources.len(), 1);
        assert!(!sources[0].create);
        assert!(sources[0].context.contains("Include costs"));
        tasks.follow_up(owner, &m).await.unwrap();
        let first = tasks.list(owner).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].source_key, sources[0].key);
        assert_eq!(first[0].description.as_deref(), Some("Include costs."));
        tasks
            .apply_change(
                owner,
                first[0].id,
                Change::Description("New details".into()),
            )
            .await
            .unwrap();
        assert_eq!(
            first[0].due.timestamp_millis(),
            (now + Duration::days(7)).timestamp_millis()
        );
        assert!(tasks.change(other, first[0].id, "confirmed").await.is_err());
        assert_eq!(first[0].remaining_minutes, None);
        tasks
            .apply_change(
                owner,
                first[0].id,
                serde_json::from_value(json!({"remaining_minutes":90})).unwrap(),
            )
            .await
            .unwrap();
        tasks.change(owner, first[0].id, "confirmed").await.unwrap();
        tasks.follow_up(owner, &m).await.unwrap();
        let after = tasks.list(owner).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].state, "confirmed");
        assert_eq!(after[0].remaining_minutes, Some(90));
        tasks
            .apply_change(owner, first[0].id, Change::RemainingMinutes(None))
            .await
            .unwrap();
        assert_eq!(tasks.list(owner).await.unwrap()[0].remaining_minutes, None);
        assert_eq!(after[0].created_at, first[0].created_at);
        assert_eq!(after[0].description.as_deref(), Some("New details"));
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
    async fn chat_and_voice_suggestions_save_descriptions() {
        let db = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Tasks::initialize(&db).await.unwrap();
        let tasks = Tasks(&db);
        let owner = Uuid::new_v4();
        tasks
            .suggest(
                owner,
                "Send proposal",
                Some("Include Priya’s cost breakdown."),
                "Send proposal",
                None,
                SuggestionSource::Chat,
            )
            .await
            .unwrap();
        tasks
            .suggest(
                owner,
                "Call Sam",
                None,
                "Call Sam about Friday’s launch",
                None,
                SuggestionSource::Voice,
            )
            .await
            .unwrap();
        let rows = tasks.list(owner).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.origin == "chat"
            && row.description.as_deref() == Some("Include Priya’s cost breakdown.")));
        assert!(rows.iter().any(|row| {
            row.origin == "voice"
                && row
                    .description
                    .as_deref()
                    .is_some_and(|text| text.contains("Friday’s launch"))
        }));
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
                        description: None,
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
        for text in ["Include the revised estimates.", "Overwrite attempt"] {
            tasks
                .apply_change(owner, rows[0].id, Change::FillDescription(text.into()))
                .await
                .unwrap();
        }
        let filled = tasks.list(owner).await.unwrap();
        assert_eq!(
            filled[0].description.as_deref(),
            Some("Include the revised estimates.")
        );
        assert_eq!(filled[0].state, rows[0].state);
        assert_eq!(filled[0].due, rows[0].due);
        assert!(filled[1].description.is_none());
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
