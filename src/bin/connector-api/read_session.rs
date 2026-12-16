use super::*;
use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use std::{sync::Mutex, time::Instant};

const MAX_ROUTES: usize = 1024;
const ROUTE_TTL: Duration = Duration::from_secs(300);

type Fingerprint = [u8; 32];
type Readers<T> = HashMap<Fingerprint, (Instant, Uuid, T)>;

#[derive(Clone)]
pub(super) struct Routes<T>(Arc<Mutex<Readers<T>>>);
impl<T> Default for Routes<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(HashMap::new())))
    }
}

impl<T: Clone> Routes<T> {
    pub(super) fn get(&self, key: &Fingerprint) -> Option<(Uuid, T)> {
        let routes = self.0.lock().ok()?;
        let (since, tenant, reader) = routes.get(key)?;
        (since.elapsed() < ROUTE_TTL).then(|| (*tenant, reader.clone()))
    }

    fn remember(&self, key: Fingerprint, tenant: Uuid, reader: T) {
        let Ok(mut routes) = self.0.lock() else {
            return;
        };
        if routes.len() >= MAX_ROUTES {
            routes.retain(|_, (since, _, _)| since.elapsed() < ROUTE_TTL);
            if routes.len() >= MAX_ROUTES {
                if let Some(oldest) = routes
                    .iter()
                    .min_by_key(|(_, (since, _, _))| *since)
                    .map(|(k, _)| *k)
                {
                    routes.remove(&oldest);
                }
            }
        }
        routes.insert(key, (Instant::now(), tenant, reader));
    }

    fn forget(&self, key: &Fingerprint) {
        if let Ok(mut routes) = self.0.lock() {
            routes.remove(key);
        }
    }
}

// Only pure reads may run before authentication completes. Provisioning and
// activity logging must happen after the current identity is confirmed.
pub(super) async fn read<T: Clone, V, O, F>(
    state: &AppState,
    routes: &Routes<T>,
    headers: &HeaderMap,
    open: impl FnOnce(Uuid) -> O,
    fetch: impl FnOnce(T) -> F,
) -> Result<V, ApiError>
where
    O: std::future::Future<Output = Result<T, ApiError>>,
    F: std::future::Future<Output = Result<V, ApiError>>,
{
    let token = bearer(headers)?;
    let key = Sha256::digest(token.as_bytes()).into();
    let authenticate = SupabaseUser::authenticate(state, token);
    if let Some((tenant, reader)) = routes.get(&key) {
        // A previously verified token can start a read concurrently. Never serve
        // the result until Supabase confirms the same account on this request.
        let (auth, rows) = tokio::join!(authenticate, fetch(reader));
        let verified = auth.and_then(|user| {
            if user.id != tenant {
                return Err(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"));
            }
            rows
        });
        if verified.is_err() {
            routes.forget(&key);
        }
        return verified;
    }
    let user = authenticate.await?;

    let reader = open(user.id).await?;
    let rows = fetch(reader.clone()).await?;
    routes.remember(key, user.id, reader);
    Ok(rows)
}

pub(super) async fn account<V, F>(
    state: &AppState,
    routes: &Routes<Uuid>,
    headers: &HeaderMap,
    fetch: impl FnOnce(Uuid) -> F,
) -> Result<V, ApiError>
where
    F: std::future::Future<Output = Result<V, ApiError>>,
{
    read(state, routes, headers, |id| async move { Ok(id) }, fetch).await
}
