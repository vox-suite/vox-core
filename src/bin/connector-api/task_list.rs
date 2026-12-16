use super::*;
use axum::{Extension, http::HeaderMap};
use sha2::{Digest, Sha256};
use std::{sync::Mutex, time::Instant};
use vox_core::tasks::{Task, TaskReader};

const MAX_ROUTES: usize = 1024;
const ROUTE_TTL: Duration = Duration::from_secs(300);

type Fingerprint = [u8; 32];
type Readers = HashMap<Fingerprint, (Instant, TaskReader)>;

#[derive(Clone, Default)]
pub(super) struct Routes(Arc<Mutex<Readers>>);

impl Routes {
    fn get(&self, key: &Fingerprint) -> Option<TaskReader> {
        let routes = self.0.lock().ok()?;
        let (since, reader) = routes.get(key)?;
        (since.elapsed() < ROUTE_TTL).then(|| reader.clone())
    }

    fn remember(&self, key: Fingerprint, reader: TaskReader) {
        let Ok(mut routes) = self.0.lock() else {
            return;
        };
        if routes.len() >= MAX_ROUTES {
            routes.retain(|_, (since, _)| since.elapsed() < ROUTE_TTL);
            if routes.len() >= MAX_ROUTES {
                if let Some(oldest) = routes
                    .iter()
                    .min_by_key(|(_, (since, _))| *since)
                    .map(|(k, _)| *k)
                {
                    routes.remove(&oldest);
                }
            }
        }
        routes.insert(key, (Instant::now(), reader));
    }

    fn forget(&self, key: &Fingerprint) {
        if let Ok(mut routes) = self.0.lock() {
            routes.remove(key);
        }
    }
}

pub(super) async fn list(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes>,
    headers: HeaderMap,
) -> Result<Json<Vec<Task>>, ApiError> {
    let token = bearer(&headers)?;
    let key = Sha256::digest(token.as_bytes()).into();
    let authenticate = SupabaseUser::authenticate(&state, token);
    if let Some(reader) = routes.get(&key) {
        // A previously verified token can start a read concurrently. Never serve
        // the result until Supabase confirms the same account on this request.
        let (auth, rows) = tokio::join!(authenticate, reader.list());
        let verified = auth.and_then(|user| {
            if user.id != reader.tenant() {
                return Err(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"));
            }
            Ok(Json(rows?))
        });
        if verified.is_err() {
            routes.forget(&key);
        }
        return verified;
    }
    let user = authenticate.await?;
    let reader = state.service.tasks().reader(user.id).await?;
    let rows = reader.list().await?;
    routes.remember(key, reader);
    Ok(Json(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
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
                    due: chrono::Utc::now(),
                    request_id: Uuid::new_v4(),
                },
            )
            .await
            .unwrap();
        assert_eq!(read().await.ok().unwrap().0[0].title, "Fresh task");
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
