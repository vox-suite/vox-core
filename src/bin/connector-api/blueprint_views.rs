// User-only projections. Never attach these records to an agent turn or a saved sheet.
// The same module readers and live Timeline inputs back their respective product pages.
use super::*;
use serde_json::Value;
use vox_core::tasks::{Change, Create, Task};

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    Tasks,
    Meetings,
    Timeline,
    GoogleCalendar,
    Github,
    Devrev,
    Finance,
    Connections,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    source: Source,
    evidence: Option<Uuid>,
    instance: Option<Uuid>,
}

fn task_row(task: &Task) -> Value {
    json!({"id":task.id,"label":task.title,"at":task.due,"group":task.state,
    "version":task.blueprint_version(),"note":format!("{} checklist items",task.subtasks.len())})
}

fn event_row(row: &Value, finance: bool, amounts: &HashMap<Uuid, Value>) -> Option<Value> {
    let event = &row["event"];
    let origin = row["evidence"][0]["source_type"].as_str()?;
    let id: Uuid = serde_json::from_value(event["id"].clone()).ok()?;
    if finance {
        if origin != "finance" {
            return None;
        }
        let a = amounts.get(&id)?;
        let minor = a["amount_minor"].as_str()?.parse::<u64>().ok()?;
        if a["direction"] != "debit" || minor > 9_007_199_254_740_991 {
            return None;
        }
        return Some(
            json!({"id":id,"label":"Posted debit","at":event["occurred_at"],"group":a["currency"],"minor":minor}),
        );
    }
    if origin == "finance" {
        return None;
    }
    Some(json!({"id":id,"label":event["title"],"group":origin,"at":event["occurred_at"]}))
}

pub(super) async fn read(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Json(Request {
        source,
        evidence,
        instance,
    }): Json<Request>,
) -> Result<impl IntoResponse, ApiError> {
    let service = &state.service;
    service.check_blueprint_access(t).await?;
    if let Some(id) = evidence {
        let text = match source {
            Source::Meetings => service
                .meeting_excerpt(t, Some(id), MeetingView::Summary)
                .await?
                .text()
                .chars()
                .take(2000)
                .collect::<String>(),
            Source::Tasks => {
                let tasks = service.tasks().list(t).await?;
                let item = tasks
                    .into_iter()
                    .find(|r| r.id == id)
                    .ok_or(ApiError(StatusCode::NOT_FOUND, "task_not_found"))?;
                let mut parts = vec![item.title, item.description.unwrap_or_default()];
                for entry in item.subtasks {
                    let step = json!(entry);
                    parts.push(format!(
                        "{} {}",
                        if step["done"] == true { "✓" } else { "○" },
                        step["title"].as_str().unwrap_or_default()
                    ));
                }
                parts.join("\n").chars().take(2000).collect()
            }
            _ => return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_reference")),
        };
        return Ok((
            [(header::CACHE_CONTROL, "private, no-store")],
            Json(json!({"id":id,"text":text})),
        ));
    }
    let provider = match source {
        Source::GoogleCalendar => Some(Provider::GoogleCalendar),
        Source::Github => Some(Provider::Github),
        Source::Devrev => Some(Provider::DevRev),
        _ => None,
    };
    if let Some(provider) = provider {
        let accounts = service.blueprint_accounts(t, provider).await?;
        if instance.is_some() || !accounts.is_empty() {
            let rows = if let Some(id) = instance {
                service.blueprint_records(t, provider, id).await?
            } else {
                vec![]
            };
            return Ok((
                [(header::CACHE_CONTROL, "private, no-store")],
                Json(json!({"accounts":accounts,"rows":rows})),
            ));
        }
    } else if instance.is_some() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "wrong_source"));
    }
    let mut rows: Vec<Value> = Vec::new();
    match source {
        Source::Tasks => rows.extend(service.tasks().list(t).await?.iter().map(task_row)),
        Source::Meetings => {
            let meetings = service.meetings().list(t, 0, 50).await?;
            for r in meetings
                .as_array()
                .ok_or(ApiError(StatusCode::BAD_GATEWAY, "invalid_meeting_page"))?
            {
                rows.push(json!({"id":r["id"],"label":r["title"],"group":r["state"],"at":r["created_ms"],
                "note":if r["has_recap"]==true{"Recap available in Meetings"}else{"Meeting record"}}));
            }
        }
        Source::Connections => {
            for link in service.module_links().list(t).await? {
                let l = json!(link);
                rows.push(json!({"id":link.id,"label":l["source"]["module"],"group":l["target_module"],"note":l["source"]["export"]}));
            }
        }
        _ => {
            let module = match source {
                Source::GoogleCalendar => Some(Provider::GoogleCalendar.module()),
                Source::Github => Some(Provider::Github.module()),
                Source::Devrev => Some(Provider::DevRev.module()),
                Source::Finance => Some(vox_core::finance::MODULE),
                _ => None,
            };
            let links = service.module_links().timeline_inputs(t).await?;
            let query = vox_core::timeline::Query {
                source: module.map(str::to_owned),
                limit: Some(50),
                spending_only: Some(source == Source::Finance),
                ..Default::default()
            };
            let page = service.timeline().query(t, query, &links).await?;
            let events = page["events"]
                .as_array()
                .ok_or(ApiError(StatusCode::BAD_GATEWAY, "invalid_timeline_page"))?;
            let mut amounts = HashMap::new();
            if source == Source::Finance && !events.is_empty() {
                let ids: Vec<Uuid> = events
                    .iter()
                    .filter_map(|e| serde_json::from_value(e["event"]["id"].clone()).ok())
                    .collect();
                amounts = service.finance().transaction_amounts(t, &ids).await?;
            }
            if service.module_links().timeline_inputs(t).await? != links {
                return Err(ApiError(StatusCode::CONFLICT, "links_changed"));
            }
            rows.extend(
                events
                    .iter()
                    .filter(|r| module.is_none_or(|m| r["evidence"][0]["source_type"] == m))
                    .filter_map(|e| event_row(e, source == Source::Finance, &amounts)),
            );
        }
    }
    rows.truncate(50);
    Ok((
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(json!({"rows":rows})),
    ))
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Create { task: Create },
    Complete { id: Uuid, version: String },
}

pub(super) async fn task(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Json(command): Json<Command>,
) -> Result<Json<Value>, ApiError> {
    state.service.check_blueprint_task_access(t).await?;
    let tasks = state.service.tasks();
    let id = match command {
        Command::Create { task } => tasks.create_with_id(t, task).await?,
        Command::Complete { id, version } => {
            tasks
                .apply_checked(t, id, Change::State("done".into()), Some(&version))
                .await?;
            id
        }
    };
    let saved = tasks
        .list(t)
        .await?
        .into_iter()
        .find(|item| item.id == id)
        .ok_or(ApiError(StatusCode::CONFLICT, "receipt_unavailable"))?;
    Ok(Json(json!({"task":task_row(&saved)})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recall {
    subject: String,
}
pub(super) async fn memory(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Json(input): Json<Recall>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(state.service.blueprint_memory(t, &input.subject).await?),
    ))
}
pub(super) async fn calendar(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Json(cmd): Json<vox_core::connections::blueprint_connectors::CalendarCommand>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(state.service.blueprint_calendar(t, cmd).await?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires isolated Postgres"]
    async fn reviewed_task_receipts_and_stale_writes() {
        let mut storage = StorageHost::connect(
            &env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        vox_core::tasks::Tasks::initialize(&storage).await.unwrap();
        storage.enable_database_blueprints().await.unwrap();
        let state = AppState {
            service: Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap()),
            agent: None,
            gemini: None,
            transcriber: None,
            auth_client: reqwest::Client::new(),
            auth_user_url: "http://127.0.0.1/".parse().unwrap(),
            auth_key: "fixture".into(),
        };
        let owner = Uuid::new_v4();
        let key = Uuid::new_v4();
        let due = chrono::Utc::now();
        let create = || {
            task(
                State(state.clone()),
                Tenant(owner),
                Json(Command::Create {
                    task: Create {
                        title: "Test view".into(),
                        description: None,
                        due,
                        request_id: key,
                    },
                }),
            )
        };
        let saved = create().await.ok().unwrap().0;
        assert_eq!(create().await.ok().unwrap().0, saved);
        let id = serde_json::from_value(saved["task"]["id"].clone()).unwrap();
        let complete = |who, version: String| {
            task(
                State(state.clone()),
                Tenant(who),
                Json(Command::Complete { id, version }),
            )
        };
        let original = saved["task"]["version"].as_str().unwrap().to_owned();
        assert!(complete(Uuid::new_v4(), original.clone()).await.is_err());
        state
            .service
            .tasks()
            .apply_change(owner, id, Change::Description("Changed".into()))
            .await
            .unwrap();
        assert!(matches!(
            complete(owner, original).await,
            Err(ApiError(StatusCode::CONFLICT, _))
        ));
        let items = state.service.tasks().list(owner).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, "confirmed");
        assert_eq!(
            complete(owner, items[0].blueprint_version())
                .await
                .ok()
                .unwrap()
                .0["task"]["group"],
            "done"
        );
    }
    #[test]
    fn only_explicit_projections_and_reviewed_commands() {
        assert!(serde_json::from_value::<Request>(json!({"source":"gmail"})).is_err());
        assert!(
            serde_json::from_value::<Request>(json!({"source":"meetings","transcript":true}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<Command>(json!({"kind":"complete","id":Uuid::new_v4()}))
                .is_err()
        );
        let id = Uuid::new_v4();
        let row = json!({"event":{"id":id,"title":"private merchant"},"evidence":[{"source_type":"finance"}]});
        let amounts = HashMap::from([(
            id,
            json!({"amount_minor":"3500","currency":"INR","direction":"debit"}),
        )]);
        assert!(event_row(&row, false, &amounts).is_none());
        assert!(event_row(&row, true, &HashMap::new()).is_none());
        let projected = event_row(&row, true, &amounts).unwrap();
        assert_eq!(projected["minor"], 3500);
        assert!(!projected.to_string().contains("merchant"));
    }
}
