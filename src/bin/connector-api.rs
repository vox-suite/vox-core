use std::{env, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Path, Query, State},
    http::{StatusCode, header, request::Parts},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use vox_connections::providers::{ProviderError, playstation, spotify};
use vox_core::{
    StorageHost,
    connections::{ConnectionError, ConnectionService},
};

#[path = "connector-api/activity_socket.rs"]
mod activity_socket;
#[cfg(test)]
#[path = "connector-api/activity_test.rs"]
mod activity_test;

const CALLBACK: &str = "/v1/connector-accounts/spotify/callback";

#[derive(Clone)]
struct AppState {
    service: Arc<ConnectionService>,
    auth_client: reqwest::Client,
    auth_user_url: url::Url,
    auth_key: Arc<str>,
}

struct Tenant(Uuid);

#[derive(Deserialize)]
struct SupabaseUser {
    id: Uuid,
    #[serde(default)]
    is_anonymous: bool,
}

impl FromRequestParts<AppState> for Tenant {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .filter(|value| !value.is_empty())
            .ok_or(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"))?;
        let response = state
            .auth_client
            .get(state.auth_user_url.clone())
            .header("apikey", state.auth_key.as_ref())
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable"))?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST
        ) {
            return Err(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"));
        }
        if !response.status().is_success() {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "auth_unavailable",
            ));
        }
        let user: SupabaseUser = response
            .json()
            .await
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable"))?;
        if user.id.is_nil() || user.is_anonymous {
            return Err(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"));
        }
        Ok(Self(user.id))
    }
}

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<ConnectionError> for ApiError {
    fn from(error: ConnectionError) -> Self {
        match error {
            ConnectionError::NotFound => Self(StatusCode::NOT_FOUND, "not_found"),
            ConnectionError::Unavailable => {
                Self(StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable")
            }
            ConnectionError::SetupExpired => Self(StatusCode::CONFLICT, "setup_expired"),
            ConnectionError::SyncRunning => Self(StatusCode::CONFLICT, "sync_running"),
            ConnectionError::Provider(ProviderError::Authorization) => {
                Self(StatusCode::BAD_REQUEST, "invalid_authorization")
            }
            ConnectionError::Provider(
                ProviderError::ReconnectRequired | ProviderError::AccountMismatch,
            ) => Self(StatusCode::UNPROCESSABLE_ENTITY, "reconnect_required"),
            ConnectionError::Provider(ProviderError::RateLimited(_)) => {
                Self(StatusCode::TOO_MANY_REQUESTS, "rate_limited")
            }
            ConnectionError::Provider(_) => {
                Self(StatusCode::BAD_GATEWAY, "provider_request_failed")
            }
            _ => Self(StatusCode::INTERNAL_SERVER_ERROR, "unavailable"),
        }
    }
}

async fn accounts(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (spotify, playstation) = state.service.provider_availability();
    Ok(Json(json!({
        "providers": { "spotify": spotify, "playstation": playstation },
        "accounts": state.service.account_statuses(tenant).await?,
    })))
}

async fn spotify_start(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
) -> Result<Json<vox_core::connections::SpotifyLink>, ApiError> {
    Ok(Json(state.service.begin_spotify_link(tenant).await?))
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
}

async fn spotify_callback(
    State(state): State<AppState>,
    Query(query): Query<Callback>,
) -> Response {
    let result = state
        .service
        .spotify_callback(&query.state, query.code.as_deref())
        .await;
    let (status, heading) = if result.is_ok() {
        (StatusCode::OK, "Spotify connected")
    } else {
        (
            StatusCode::BAD_REQUEST,
            "Spotify setup could not be completed",
        )
    };
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{heading}</title><h1>{heading}</h1><p>Return to Vox Desktop. You can close this tab.</p></html>"
    );
    (
        status,
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; frame-ancestors 'none'",
            ),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(html),
    )
        .into_response()
}

async fn spotify_status(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(setup): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({ "status": state.service.spotify_link_status(tenant, setup).await? }),
    ))
}

async fn spotify_cancel(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(setup): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.service.cancel_spotify_link(tenant, setup).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PlaystationLink {
    npsso: String,
}

async fn playstation_link(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<PlaystationLink>,
) -> Result<Json<vox_core::connections::ConnectedAccount>, ApiError> {
    Ok(Json(
        state.service.link_playstation(tenant, &input.npsso).await?,
    ))
}

async fn sync(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(instance): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.service.start_sync(tenant, instance).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    response
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/health/ready", get(ready))
        .route("/v1/connector-accounts", get(accounts))
        .route("/v1/canvas/activity", get(activity_socket::connect))
        .route("/v1/connector-accounts/spotify/start", post(spotify_start))
        .route(CALLBACK, get(spotify_callback))
        .route(
            "/v1/connector-accounts/spotify/setup/{setup}",
            get(spotify_status).delete(spotify_cancel),
        )
        .route(
            "/v1/connector-accounts/playstation/link",
            post(playstation_link),
        )
        .route("/v1/connector-accounts/{instance}/sync", post(sync))
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::map_response(no_store))
        .with_state(state)
}

async fn ready(State(state): State<AppState>) -> StatusCode {
    match tokio::time::timeout(Duration::from_secs(2), state.service.ready()).await {
        Ok(Ok(())) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn required(name: &str) -> Result<String, String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{name} is required"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let admin = required("VOX_STORAGE_ADMIN_URL")?;
    let runtime = required("VOX_STORAGE_RUNTIME_URL")?;
    let auth_url = required("VOX_SUPABASE_URL")?;
    let auth_user_url =
        url::Url::parse(&format!("{}/auth/v1/user", auth_url.trim_end_matches('/')))?;
    let auth_key = required("VOX_SUPABASE_ANON_KEY")?.into();
    let key: [u8; 32] = hex::decode(required("VOX_CONNECTOR_KEY")?.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("VOX_CONNECTOR_KEY must have 64 hex characters")?;
    let spotify = if let Ok(client_id) = env::var("SPOTIFY_CLIENT_ID") {
        let callback = required("SPOTIFY_REDIRECT_URI")?;
        let parsed = url::Url::parse(&callback)?;
        if parsed.path() != CALLBACK || parsed.query().is_some() {
            return Err("SPOTIFY_REDIRECT_URI must point to the connector API callback".into());
        }
        Some(spotify::Client::new(&client_id, &callback)?)
    } else {
        None
    };
    let playstation = if let Ok(client_id) = env::var("PSN_CLIENT_ID") {
        Some(playstation::Client::new(
            &client_id,
            &required("PSN_CLIENT_SECRET")?,
            &required("PSN_REDIRECT_URI")?,
        )?)
    } else {
        None
    };
    let storage = StorageHost::connect(&admin, &runtime).await?;
    let service = Arc::new(ConnectionService::new(storage, &key, spotify, playstation)?);
    let state = AppState {
        service,
        auth_user_url,
        auth_key,
        auth_client: reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
    };
    let bind = env::var("VOX_CONNECTOR_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    eprintln!("Connector API listening on {bind}");
    axum::serve(listener, app(state)).await?;
    Ok(())
}
