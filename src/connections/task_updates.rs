use super::{ConnectionError, ConnectionService, Provider, Result};
use crate::tasks::plans::Source;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, LazyLock};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, FunctionOperation, ModelAccess, ModuleFunction, ModuleSpec,
    RegisteredFunction, Storage, providers::devrev,
};

struct SyncTasks;
impl ModuleFunction for SyncTasks {
    const MODULE: &'static str = devrev::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "sync_devrev_tasks",
        label: "Sync suggested tasks",
        icon: "list-todo",
        purpose: "Plan personal tasks from assigned issues, tickets and comments",
        operation: FunctionOperation::Sync,
        resource: Some(devrev::WORK),
        input_schema: "vox.connector_account.v1",
        output_schema: "vox.task_updates.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
pub(super) fn spec() -> ModuleSpec {
    static FUNCTIONS: LazyLock<Vec<RegisteredFunction>> = LazyLock::new(|| {
        let mut f = devrev::module_spec().functions.to_vec();
        f.push(RegisteredFunction::new(&SyncTasks));
        f
    });
    let mut spec = devrev::module_spec();
    spec.functions = &FUNCTIONS;
    spec
}

impl ConnectionService {
    pub fn with_task_agent(mut self, agent: Option<Arc<crate::agent::Agent>>) -> Self {
        self.task_agent = agent;
        self
    }

    pub(super) fn schedule_devrev_tasks(self: &Arc<Self>, tenant: Uuid, id: Uuid) {
        if self.task_agent.is_none() {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            if service.sync_devrev_tasks(tenant, id).await.is_err() {
                eprintln!("DevRev task planning unavailable")
            }
        });
    }

    pub fn schedule_meeting_tasks(self: &Arc<Self>, tenant: Uuid, id: Uuid) {
        if self.task_agent.is_none() {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            if service.plan_meeting_tasks(tenant, id).await.is_err() {
                eprintln!("Meeting task planning unavailable")
            }
        });
    }

    async fn plan_meeting_tasks(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        let spec =
            crate::modules::spec(crate::meetings::MODULE).ok_or(ConnectionError::NotFound)?;
        let sources = spec
            .function::<crate::meetings::ReadSummary>()?
            .commitments(self, tenant, id)
            .await?;
        if !sources.is_empty() {
            self.tasks()
                .plan(
                    tenant,
                    self.task_agent
                        .as_deref()
                        .ok_or(ConnectionError::Unavailable)?,
                    sources,
                )
                .await?;
        }
        Ok(())
    }

    pub async fn sync_devrev_tasks(&self, tenant: Uuid, instance: Uuid) -> Result<usize> {
        let agent = self
            .task_agent
            .as_deref()
            .ok_or(ConnectionError::Unavailable)?;
        self.devrev()?;
        Provider::DevRev.spec().function::<SyncTasks>()?;
        if self
            .connector_contracts(tenant)
            .await?
            .get(devrev::MODULE)
            .is_some_and(|c| !c.sync_to_database)
        {
            return Err(ConnectionError::SyncPaused);
        }
        let scope = self
            .connector_scope(tenant, Provider::DevRev, instance)
            .await?;
        scope.list(devrev::WORK, None, 1).await?;
        let (account, auth) = self.credentials(tenant, instance, false).await?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(12))
            .build()
            .map_err(|_| ConnectionError::Unavailable)?;
        let request = |path: &str, body: Value| {
            http.post(format!("https://api.devrev.ai/{path}"))
                .bearer_auth(&auth.access_token)
                .json(&body)
                .send()
        };
        let filters = json!({
            "type":["ticket","issue"],
            "owned_by":[account.account_id],
            "limit":12,
            "sort_by":["modified_date:desc"]
        });
        let page = request("works.list", filters)
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| ConnectionError::Unavailable)?
            .json::<Value>()
            .await
            .map_err(|_| ConnectionError::Unavailable)?;
        use futures_util::{StreamExt, stream};
        let works = page["works"]
            .as_array()
            .ok_or(ConnectionError::Unavailable)?;
        let mut requests = Vec::new();
        for work in works.iter().take(12) {
            let Some(source) = assigned(instance, &account.account_id, work) else {
                continue;
            };
            let comments = request(
                "timeline-entries.list",
                json!({"object":work["id"],"limit":5}),
            );
            requests.push((source, comments));
        }
        let sources = stream::iter(requests)
            .map(|(mut source, comments)| async move {
                if let Ok(response) = comments.await.and_then(|r| r.error_for_status())
                    && let Ok(v) = response.json::<Value>().await
                {
                    for entry in v["timeline_entries"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .take(5)
                    {
                        if let Some(body) = entry["body"].as_str() {
                            source.context.push_str("\nComment: ");
                            source.context.extend(body.chars().take(800));
                        }
                    }
                }
                source
            })
            .buffered(3)
            .collect()
            .await;
        scope.list(devrev::WORK, None, 1).await?;
        Ok(self.tasks().plan(tenant, agent, sources).await?)
    }
}

fn assigned(instance: Uuid, owner: &str, w: &Value) -> Option<Source> {
    let id = w["id"].as_str()?;
    if !id.starts_with("don:") || !w["owned_by"].as_array()?.iter().any(|v| v["id"] == owner) {
        return None;
    }
    let reference = w["display_id"].as_str()?;
    if reference.len() > 50
        || !reference
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let recent = w["modified_date"]
        .as_str()?
        .parse::<chrono::DateTime<chrono::Utc>>()
        .ok()?
        > chrono::Utc::now() - chrono::Duration::days(14);
    let closed = matches!(
        w["stage"]["state"].as_str(),
        Some("closed" | "resolved" | "canceled")
    ) || w["closed_date"].is_string();
    Some(Source {
        key: format!("devrev:{instance}:{:x}", Sha256::digest(id.as_bytes())),
        origin: "devrev",
        reference: reference.into(),
        create: recent && !closed,
        context: format!(
            "{} · {}\nStage: {}\n{}",
            reference,
            w["title"].as_str()?.chars().take(500).collect::<String>(),
            w["stage"]["name"].as_str().unwrap_or_default(),
            w["body"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(3000)
                .collect::<String>()
        ),
    })
}

#[test]
fn task_sources_are_account_scoped_and_skip_closed_work() {
    let instance = Uuid::new_v4();
    let mut work = json!({"id":"don:core:issue:10","display_id":"ISS-10","title":"Fix search","modified_date":chrono::Utc::now(),"owned_by":[{"id":"me"}],"stage":{"name":"in_progress"}});
    assert!(assigned(instance, "other", &work).is_none());
    let open = assigned(instance, "me", &work).unwrap();
    assert!(open.create);
    assert_ne!(assigned(Uuid::new_v4(), "me", &work).unwrap().key, open.key);
    work["stage"]["state"] = json!("closed");
    let closed = assigned(instance, "me", &work).unwrap();
    assert!(!closed.create);
    assert_eq!(closed.key, open.key);
}
