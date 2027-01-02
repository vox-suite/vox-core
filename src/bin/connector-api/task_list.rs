use super::*;
use axum::{Extension, http::HeaderMap};
use vox_core::tasks::{Task, TaskReader};
// Only task-list clients receive this comparison value. Keep estimates and
// other background metadata out so they never prompt a drawing refresh.
#[derive(serde::Serialize)]
pub(super) struct TaskView {
    #[serde(flatten)]
    task: Task,
    #[serde(skip_serializing_if = "Option::is_none")]
    blueprint_version: Option<String>,
}
impl TaskView {
    fn new(task: Task, enabled: bool) -> Self {
        if !enabled {
            return Self {
                task,
                blueprint_version: None,
            };
        }
        let blueprint_version = task.blueprint_version();
        Self {
            task,
            blueprint_version: Some(blueprint_version),
        }
    }
}

type Routes = read_session::Routes<TaskReader>;
pub(super) async fn list(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes>,
    headers: HeaderMap,
) -> Result<Json<Vec<TaskView>>, ApiError> {
    let service = &state.service;
    read_session::read(
        &state,
        &routes,
        &headers,
        |id| async move { Ok(service.tasks().reader(id).await?) },
        |reader| async move {
            let tasks = reader.list().await?;
            if tasks.iter().any(Task::needs_estimate) {
                service.schedule_effort(reader.tenant());
            }
            Ok(Json(
                tasks
                    .into_iter()
                    .map(|task| TaskView::new(task, service.blueprints_enabled()))
                    .collect(),
            ))
        },
    )
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use vox_core::tasks::{Create, Tasks};

    #[tokio::test]
    #[ignore = "requires isolated Postgres"]
    async fn repeat_reads_recheck_identity_and_see_committed_tasks() {
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let auth = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/user", auth.local_addr().unwrap());
        let identity = Router::new().route(
            "/user",
            get(move || {
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    match attempt {
                        0 | 1 | 3 => Json(json!({"id":owner})).into_response(),
                        2 | 5 => Json(json!({"id":other})).into_response(),
                        _ => StatusCode::UNAUTHORIZED.into_response(),
                    }
                }
            }),
        );
        tokio::spawn(async move { axum::serve(auth, identity).await.unwrap() });
        let storage = StorageHost::connect(
            &env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Tasks::initialize(&storage).await.unwrap();
        let state = AppState {
            service: Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap()),
            agent: None,
            gemini: None,
            transcriber: None,
            auth_client: reqwest::Client::new(),
            auth_user_url: url.parse().unwrap(),
            auth_key: "fixture".into(),
        };
        let routes = Routes::default();
        let read = || {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, "Bearer fixture".parse().unwrap());
            list(State(state.clone()), Extension(routes.clone()), headers)
        };
        let key = Sha256::digest(b"fixture").into();
        assert!(read().await.ok().unwrap().0.is_empty());
        assert!(routes.get(&key).is_some());
        state
            .service
            .tasks()
            .create(
                owner,
                Create {
                    title: "Fresh task".into(),
                    description: None,
                    due: chrono::Utc::now(),
                    request_id: Uuid::new_v4(),
                },
            )
            .await
            .unwrap();
        let row = read().await.ok().unwrap().0.remove(0);
        assert_eq!(row.task.title, "Fresh task");
        assert!(row.blueprint_version.is_none());
        let original = TaskView::new(row.task, true);
        let mut task = original.task;
        task.remaining_minutes = Some(48);
        let estimate = TaskView::new(task, true);
        assert_eq!(estimate.blueprint_version, original.blueprint_version);
        let mut task = estimate.task;
        task.description = Some("New description".into());
        let changed = TaskView::new(task, true);
        assert_ne!(changed.blueprint_version, original.blueprint_version);
        let mut task = changed.task;
        task.subtasks = serde_json::from_value(json!([{
            "id":Uuid::new_v4(),"title":"Review","done":false,"manual":true
        }]))
        .unwrap();
        assert_ne!(
            TaskView::new(task, true).blueprint_version,
            changed.blueprint_version
        );
        assert!(matches!(
            read().await,
            Err(ApiError(StatusCode::UNAUTHORIZED, _))
        ));
        assert!(routes.get(&key).is_none());
        assert_eq!(read().await.ok().unwrap().0.len(), 1);
        assert!(matches!(
            read().await,
            Err(ApiError(StatusCode::UNAUTHORIZED, _))
        ));
        assert!(routes.get(&key).is_none());
        assert!(read().await.ok().unwrap().0.is_empty());
    }
}
