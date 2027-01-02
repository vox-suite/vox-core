use std::{collections::HashMap, env, sync::Arc, time::Duration};
use vox_core::connections::agent_identity::AgentIdentity;
use vox_core::connections::meeting_access::{MeetingAccess, MeetingAccessUpdate, MeetingView};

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
use vox_connections::providers::{
    ProviderError, devrev, github, google, playstation, spotify, steam,
};
use vox_core::{
    StorageHost,
    activity::AgentTrace,
    agent::{Agent, AgentError, ConnectorTurn, VoiceExchange},
    connections::{ConnectionError, ConnectionService, OAuthLink, Provider},
    policy::Rule,
};

#[path = "connector-api/activity_socket.rs"]
mod activity_socket;
#[cfg(test)]
#[path = "connector-api/activity_test.rs"]
mod activity_test;
#[path = "connector-api/blueprint_views.rs"]
mod blueprint_views;
#[path = "connector-api/home.rs"]
mod home;
#[cfg(test)]
#[path = "connector-api/kram_test.rs"]
mod kram_test;
#[path = "connector-api/meeting_mcp.rs"]
mod meeting_mcp;
#[path = "connector-api/meeting_transcription.rs"]
mod meeting_transcription;
#[path = "connector-api/memory.rs"]
mod memory;
#[path = "connector-api/read_session.rs"]
mod read_session;
#[path = "connector-api/read_voice.rs"]
mod read_voice;
#[path = "connector-api/task_list.rs"]
mod task_list;
use axum::{Extension, http::HeaderMap};
use read_session::Routes;
use vox_core::meetings::MeetingReader;
#[path = "connector-api/timeline_api.rs"]
mod timeline_api;
#[cfg(test)]
#[path = "connector-api/timeline_test.rs"]
mod timeline_test;

const CALLBACK: &str = "/v1/connector-accounts/spotify/callback";
const REGISTERED_SPOTIFY_CALLBACK: &str = "/v1/connectors/spotify/callback";
const STEAM_CALLBACK: &str = "/v1/connectors/steam/callback";
const GOOGLE_CALLBACK: &str = "/v1/connectors/google/callback";

#[derive(Clone)]
struct AppState {
    service: Arc<ConnectionService>,
    agent: Option<Arc<Agent>>,
    gemini: Option<Arc<vox_core::meetings::transcription::gemini::Gemini>>,
    transcriber: Option<Arc<vox_core::meetings::transcription::Transcriber>>,
    auth_client: reqwest::Client,
    auth_user_url: url::Url,
    auth_key: Arc<str>,
}

#[path = "connector-api/phone_setup.rs"]
mod phone_setup;

struct Tenant(Uuid);

#[derive(Deserialize)]
struct SupabaseUser {
    id: Uuid,
    #[serde(default)]
    is_anonymous: bool,
    phone: Option<String>,
    phone_confirmed_at: Option<String>,
    new_phone: Option<String>,
}

impl FromRequestParts<AppState> for SupabaseUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Self::authenticate(state, bearer(&parts.headers)?).await
    }
}

fn bearer(headers: &axum::http::HeaderMap) -> Result<&str, ApiError> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| !value.is_empty())
        .ok_or(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"))
}

impl SupabaseUser {
    async fn authenticate(state: &AppState, token: &str) -> Result<Self, ApiError> {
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
        Ok(user)
    }
}

impl FromRequestParts<AppState> for Tenant {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Ok(Self(
            SupabaseUser::from_request_parts(parts, state).await?.id,
        ))
    }
}

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<vox_connections::StorageError> for ApiError {
    fn from(error: vox_connections::StorageError) -> Self {
        use vox_connections::StorageError;
        match error {
            StorageError::Denied => Self(StatusCode::FORBIDDEN, "permission_denied"),
            StorageError::NotFound => Self(StatusCode::NOT_FOUND, "not_found"),
            StorageError::Invalid(_) => Self(StatusCode::BAD_REQUEST, "invalid_input"),
            StorageError::Conflict | StorageError::OperationConflict => {
                Self(StatusCode::CONFLICT, "conflict")
            }
            _ => Self(StatusCode::INTERNAL_SERVER_ERROR, "unavailable"),
        }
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
            ConnectionError::Storage(error) => error.into(),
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
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = &state.service;
    read_session::account(&state, &routes, &headers, |tenant| async move {
        Ok(Json(json!({
            "providers": service.provider_availability(),
            "accounts": service.account_statuses(tenant).await?,
        })))
    })
    .await
}

async fn connector_runs(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
    Path(provider): Path<Provider>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = &state.service;
    read_session::account(&state, &routes, &headers, |tenant| async move {
        Ok(Json(
            json!({ "runs": service.sync_runs(tenant, provider).await? }),
        ))
    })
    .await
}

async fn topology(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (tenant, data) = read_session::account(&state, &routes, &headers, |tenant| {
        load_topology(&state, tenant)
    })
    .await?;
    Ok(Json(ensure_topology(&state, tenant, data).await?.0))
}

async fn connections_snapshot(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = &state.service;
    let app = &state;
    let (accounts, (tenant, data)) =
        read_session::account(&state, &routes, &headers, |tenant| async move {
            tokio::try_join!(
                async { Ok::<_, ApiError>(service.account_statuses(tenant).await?) },
                load_topology(app, tenant)
            )
        })
        .await?;
    let (topology, links) = ensure_topology(&state, tenant, data).await?;
    Ok(Json(
        json!({"accounts":accounts,"topology":topology,"module_links":{"links":links}}),
    ))
}

type Topology = (serde_json::Value, Vec<vox_core::module_links::ModuleLink>);
async fn ensure_topology(
    state: &AppState,
    tenant: Uuid,
    data: Option<Topology>,
) -> Result<Topology, ApiError> {
    if let Some(data) = data {
        return Ok(data);
    }
    state.service.finance().instance(tenant).await?;
    state.service.meetings().instance(tenant).await?;
    state.service.timeline_instance(tenant).await?;
    load_topology(state, tenant)
        .await?
        .1
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR, "unavailable"))
}
async fn load_topology(
    state: &AppState,
    tenant: Uuid,
) -> Result<(Uuid, Option<Topology>), ApiError> {
    let module_links = state.service.module_links();
    let (storage, contracts, links) = tokio::try_join!(
        state.service.storage_edges(tenant),
        state.service.connector_contracts(tenant),
        async { Ok::<_, ConnectionError>(module_links.list(tenant).await?) }
    )?;
    let instance = |module: &str| {
        storage
            .iter()
            .find_map(|edge| edge.storage_instance(module))
    };
    let Some(finance_instance) = instance(vox_core::finance::MODULE) else {
        return Ok((tenant, None));
    };
    let Some(meeting_instance) = instance(vox_core::meetings::MODULE) else {
        return Ok((tenant, None));
    };
    let Some(timeline_instance) = instance(vox_core::timeline::MODULE) else {
        return Ok((tenant, None));
    };
    let mut providers = state.service.provider_availability();
    let installed = instance(vox_core::connections::memory::MODULE).is_some();
    providers["memory"] = json!(state.service.memory_available(tenant, installed).await?);
    if providers["fold"] == true {
        providers["fold_connected"] = state.service.fold_status(tenant).await?["connected"].clone();
    }
    let (mut modules, mut edges) =
        vox_core::module_catalog(providers, state.agent.is_some(), timeline_instance);
    for module in &mut modules {
        if module["id"] == vox_core::connections::memory::MODULE {
            vox_core::connections::memory::project_catalog(
                module,
                &storage,
                state.service.memory_enabled(),
            );
            if state.agent.is_some()
                && let Some(edge) = state.service.memory(tenant)?.chat_catalog(module).await
            {
                edges.push(edge);
            }
        }
        if module["id"] == vox_core::connections::blueprints::MODULE {
            module["available"] = json!(state.service.blueprints_enabled());
            module["instance_id"] = json!(instance(vox_core::connections::blueprints::MODULE));
        }
        if module["id"] == vox_core::kram::MODULE {
            module["instance_id"] = json!(instance(vox_core::kram::MODULE));
            module["available"] = json!(state.service.kram_enabled());
        }
        if module["id"] == vox_core::finance::MODULE {
            module["instance_id"] = json!(finance_instance);
        }
        if module["id"] == vox_core::meetings::MODULE {
            module["instance_id"] = json!(meeting_instance);
        }
        if let Some(provider) = Provider::ALL
            .into_iter()
            .find(|p| module["id"] == p.module())
        {
            let contract = contracts
                .get(provider.module())
                .cloned()
                .unwrap_or_else(|| vox_core::connections::ConnectorContract::defaults(provider));
            module["contract"] = json!(contract);
        }
    }
    edges.retain(|edge| edge.allowed_by_contract(&contracts));
    edges.extend(
        storage
            .iter()
            .filter_map(|edge| edge.sync_contract_edge(&contracts)),
    );
    edges.extend(storage);
    edges.extend(vox_core::module_links::ModuleLinks::edges(&links));
    Ok((
        tenant,
        Some((
            json!({ "coverage": "partial", "modules": modules, "edges": edges }),
            links,
        )),
    ))
}

async fn save_connector_contract(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(provider): Path<Provider>,
    Json(contract): Json<vox_core::connections::ConnectorContract>,
) -> Result<StatusCode, ApiError> {
    state
        .service
        .save_connector_contract(tenant, provider, contract)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_module_links(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = &state.service;
    read_session::account(&state, &routes, &headers, |tenant| async move {
        let links = service.module_links().list(tenant).await?;
        Ok(Json(json!({"links": links})))
    })
    .await
}

async fn create_module_link(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(request): Json<vox_core::module_links::LinkRequest>,
) -> Result<Json<vox_core::module_links::ModuleLink>, ApiError> {
    Ok(Json(
        state.service.module_links().create(tenant, request).await?,
    ))
}

async fn delete_module_link(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.service.module_links().delete(tenant, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ChatInput {
    memory_version: Option<u16>,
    memory_mode: Option<String>,
    #[serde(default)]
    meetings_only: bool,
    timezone: Option<String>,
    message: String,
    activity_source: Option<Uuid>,
}
impl ChatInput {
    fn uses_memory(&self) -> bool {
        self.memory_version == Some(1)
            && self.memory_mode.as_deref() == Some("use")
            && self.activity_source.is_none()
            && !self.meetings_only
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceMemory {
    version: u8,
    finalized: bool,
    turn: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceTurn {
    memory: Option<VoiceMemory>,
    #[serde(default)]
    workspace_v1: bool,
    blueprint: Option<vox_core::agent::blueprint::Context>,
    desktop_session: Option<Uuid>,
    #[serde(default)]
    identity: AgentIdentity,
    transcript: String,
    history: Vec<VoiceExchange>,
}

async fn get_identity(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
) -> Result<Json<AgentIdentity>, ApiError> {
    let service = &state.service;
    read_session::account(&state, &routes, &headers, |tenant| async move {
        Ok(Json(service.agent_identity(tenant).await?))
    })
    .await
}

async fn save_identity(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(identity): Json<AgentIdentity>,
) -> Result<Json<AgentIdentity>, ApiError> {
    if !identity.valid() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_agent_name"));
    }
    state.service.save_agent_identity(tenant, &identity).await?;
    Ok(Json(identity))
}

#[derive(Deserialize)]
struct Caller {
    number: String,
}

async fn phone_identity(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(caller): Json<Caller>,
) -> Result<Json<AgentIdentity>, ApiError> {
    require_bridge(&headers)?;
    state
        .service
        .caller_identity(&caller.number)
        .await?
        .map(Json)
        .ok_or(ApiError(StatusCode::FORBIDDEN, "verified_phone_required"))
}

fn require_bridge(headers: &axum::http::HeaderMap) -> Result<(), ApiError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    let expected = env::var("VOX_VOICE_SERVICE_TOKEN")
        .ok()
        .filter(|s| !s.is_empty());
    if expected.is_none() || token != expected.as_deref() {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "bridge_required"));
    }
    Ok(())
}

async fn issue_desktop_voice(
    State(state): State<AppState>,
    user: SupabaseUser,
) -> Result<Json<vox_core::connections::desktop_voice::VoiceTicket>, ApiError> {
    if user.phone_confirmed_at.is_none() || user.phone.as_deref().is_none_or(str::is_empty) {
        return Err(ApiError(StatusCode::FORBIDDEN, "verified_phone_required"));
    }
    Ok(Json(state.service.issue_desktop_voice(user.id).await?))
}

#[derive(Deserialize)]
struct DesktopTicket {
    ticket: Uuid,
}

async fn redeem_desktop_voice(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(input): Json<DesktopTicket>,
) -> Result<Json<vox_core::connections::desktop_voice::DesktopVoiceSession>, ApiError> {
    require_bridge(&headers)?;
    state
        .service
        .redeem_desktop_voice(input.ticket)
        .await?
        .map(Json)
        .ok_or(ApiError(StatusCode::UNAUTHORIZED, "invalid_voice_ticket"))
}

async fn voice_reply(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    require_bridge(&headers)?;
    let agent = state.agent.as_ref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "agent_unavailable",
    ))?;
    if headers.get("x-vox-preview").is_some_and(|v| v == "1")
        && headers.contains_key("x-vox-desktop")
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/x-ndjson")
    {
        return Ok(read_voice::duplex(state, headers, request));
    }
    let (turn, owner, lookup_ms, early, drafts, prepared) =
        read_voice::receive(&state, &headers, request, None).await?;
    if turn.memory.is_some()
        && (!turn.accepts_memory(owner, &headers) || early.is_some() || prepared.is_some())
    {
        return Err(ApiError(StatusCode::FORBIDDEN, "voice_memory_denied"));
    }
    let scope = owner.map(|tenant| (state.service.as_ref(), tenant));
    // Keep the legacy JSON contract for phone, drawings, and older Bridges.
    if turn.blueprint.is_none()
        && headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) == Some("application/x-ndjson")
        && let Some((_, tenant)) = scope
    {
        let lead = prepared.as_ref().map(|(lead, _)| *lead);
        let rx = match prepared {
            Some((_, rx)) => rx,
            None => read_voice::start(
                agent.clone(),
                state.service.clone(),
                tenant,
                turn,
                early,
                None,
                None,
            ),
        };
        let frames = futures_util::stream::unfold(rx, |mut rx| async move {
            let line = format!("{}\n", rx.recv().await?);
            Some((Ok::<_, std::convert::Infallible>(line), rx))
        });
        return Ok((
            [
                ("content-type", "application/x-ndjson".to_owned()),
                ("x-vox-owner-ms", lookup_ms.to_string()),
                ("x-vox-prepared", early.is_some().to_string()),
                ("x-vox-drafts", drafts.to_string()),
                (
                    "x-vox-draft-lead-ms",
                    lead.map(|ms| ms.to_string()).unwrap_or_default(),
                ),
            ],
            axum::body::Body::from_stream(frames),
        )
            .into_response());
    }
    if turn.workspace_v1 && scope.is_some() {
        let reply = agent
            .voice_action(
                &turn.identity,
                &turn.history,
                &turn.transcript,
                scope,
                true,
                turn.blueprint.as_ref().map(|c| c.workspace_title()),
            )
            .await
            .map_err(agent_error)?;
        if !reply.is_null() {
            return Ok(Json(reply).into_response());
        }
    }
    if let Some(context) = turn.blueprint {
        if scope.is_none() {
            return Err(ApiError(StatusCode::FORBIDDEN, "desktop_session_required"));
        }
        return agent
            .blueprint_reply(&turn.transcript, context)
            .await
            .map(|v| Json(v).into_response())
            .map_err(agent_error);
    }
    let reply = agent
        .scoped_voice_reply(&turn.identity, &turn.history, &turn.transcript, scope)
        .await
        .map_err(agent_error)?;
    Ok(Json(json!({"reply":reply})).into_response())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewActions {
    include_unknown: bool,
}
async fn review_actions(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Path(id): Path<Uuid>,
    Json(options): Json<ReviewActions>,
) -> Result<StatusCode, ApiError> {
    state
        .service
        .tasks()
        .import_meeting(t, id, options.include_unknown)
        .await?;
    state.service.schedule_meeting_tasks(t, id);
    Ok(StatusCode::NO_CONTENT)
}
struct ActionOwner(Uuid, bool);
impl FromRequestParts<AppState> for ActionOwner {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        if let Some(token) = parts.headers.get("x-vox-widget") {
            return Ok(Self(
                state
                    .service
                    .widget_owner(token.to_str().unwrap_or_default())?,
                true,
            ));
        }
        Ok(Self(
            Tenant::from_request_parts(parts, state).await?.0,
            false,
        ))
    }
}
async fn widget_ticket(
    State(s): State<AppState>,
    Tenant(t): Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(json!({"ticket":s.service.widget_ticket(t)?})))
}
async fn actions(
    State(s): State<AppState>,
    ActionOwner(t, widget): ActionOwner,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mut list = json!(s.service.actions(t).await?);
    if widget && let Some(items) = list.as_array_mut() {
        for item in items {
            if let Some(fields) = item.as_object_mut() {
                fields.remove("why");
            }
        }
    }
    Ok(Json(json!({"actions":list})))
}
async fn configure_actions(
    State(s): State<AppState>,
    Tenant(t): Tenant,
    Json(change): Json<vox_core::connections::actions::Change>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({"actions":s.service.configure_actions(t,change).await?}),
    ))
}
async fn finish_action(
    State(s): State<AppState>,
    ActionOwner(t, widget): ActionOwner,
    Json(input): Json<vox_core::connections::actions::Capture>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if widget && !input.is_mac_widget() {
        return Err(ApiError(StatusCode::FORBIDDEN, "widget_source"));
    }
    if !s.service.kram_enabled() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "kram_key_missing",
        ));
    }
    s.service.finish_action(t, input).await?;
    Ok(Json(json!({"ok":true})))
}
async fn record_kram(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<vox_core::kram::Entry>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.service.kram_enabled() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "kram_key_missing",
        ));
    }
    state.service.record_kram(tenant, input).await?;
    Ok(Json(json!({"ok":true})))
}

async fn create_task(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Json(c): Json<vox_core::tasks::Create>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.service.tasks().create(t, c).await?;
    Ok(Json(json!({"ok":true})))
}
async fn change_task(
    State(state): State<AppState>,
    Tenant(t): Tenant,
    Path(id): Path<Uuid>,
    Json(c): Json<vox_core::tasks::Change>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.service.tasks().apply_change(t, id, c).await?;
    Ok(Json(json!({"ok":true})))
}
async fn get_meeting_access(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<Uuid>>,
    headers: HeaderMap,
) -> Result<Json<MeetingAccess>, ApiError> {
    let service = &state.service;
    read_session::account(&state, &routes, &headers, |tenant| async move {
        Ok(Json(service.meeting_access(tenant).await?))
    })
    .await
}

async fn set_meeting_access(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(access): Json<MeetingAccessUpdate>,
) -> Result<Json<MeetingAccess>, ApiError> {
    if access.summary.is_none() && access.transcript.is_none() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "empty_meeting_access_update",
        ));
    }
    let access = state.service.set_meeting_access(tenant, access).await?;
    state.service.schedule_meeting_index(tenant);
    Ok(Json(access))
}

#[derive(Deserialize)]
struct MeetingPage {
    offset: Option<u32>,
    limit: Option<u32>,
    search: Option<String>,
}

async fn list_meetings(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<MeetingReader>>,
    headers: HeaderMap,
    Query(page): Query<MeetingPage>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = &state.service;
    read_session::read(
        &state,
        &routes,
        &headers,
        |tenant| async move { Ok(service.meetings().reader(tenant).await?) },
        |reader| async move {
            Ok(Json(
                reader
                    .search(
                        page.offset.unwrap_or(0),
                        page.limit.unwrap_or(20),
                        page.search,
                    )
                    .await
                    .map_err(ConnectionError::from)?,
            ))
        },
    )
    .await
}

async fn get_meeting(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<MeetingReader>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = &state.service;
    read_session::read(
        &state,
        &routes,
        &headers,
        |tenant| async move { Ok(service.meetings().reader(tenant).await?) },
        |reader| async move { Ok(Json(reader.get(id).await.map_err(ConnectionError::from)?)) },
    )
    .await
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum MeetingEdit {
    Title {
        title: String,
    },
    Speaker {
        speaker: vox_core::meetings::SpeakerRename,
    },
}

#[test]
fn meeting_edit_accepts_one_operation_only() {
    let edit = json!({"name":"Priya","previous":"Speaker 1","source":"mic","revision":4});
    assert!(serde_json::from_value::<MeetingEdit>(json!({"title":"Weekly"})).is_ok());
    assert!(serde_json::from_value::<MeetingEdit>(json!({"speaker":edit})).is_ok());
    assert!(
        serde_json::from_value::<MeetingEdit>(json!({"title":"Weekly","speaker":edit})).is_err()
    );
}

async fn rename_meeting(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(id): Path<Uuid>,
    Json(input): Json<MeetingEdit>,
) -> Result<StatusCode, ApiError> {
    let meetings = state.service.meetings();
    match input {
        MeetingEdit::Title { title } => meetings.rename(tenant, id, &title).await?,
        MeetingEdit::Speaker { speaker } => meetings.rename_speaker(tenant, id, speaker).await?,
    }
    state.service.schedule_meeting_index(tenant);
    Ok(StatusCode::NO_CONTENT)
}

async fn save_meeting(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(capture): Json<vox_core::meetings::Capture>,
) -> Result<StatusCode, ApiError> {
    let analyzed = capture.analyzed_id();
    state
        .service
        .meetings()
        .save(tenant, capture)
        .await
        .map_err(ConnectionError::from)?;
    if let Some(id) = analyzed {
        state.service.schedule_meeting_tasks(tenant, id);
    }
    state.service.schedule_meeting_index(tenant);
    Ok(StatusCode::NO_CONTENT)
}

async fn meeting_excerpt(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<MeetingLookup>,
) -> Result<Json<vox_core::meetings::Excerpt>, ApiError> {
    Ok(Json(
        state
            .service
            .meeting_excerpt(tenant, input.meeting_id, input.view)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MeetingLookup {
    meeting_id: Option<Uuid>,
    view: MeetingView,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MeetingQuestion {
    view: MeetingView,
    question: String,
    meeting_id: Option<Uuid>,
}

async fn ask_meeting(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<MeetingQuestion>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let identity = state.service.agent_identity(tenant).await?;
    let context = state
        .service
        .meeting_excerpt(tenant, input.meeting_id, input.view)
        .await?;
    let agent = state.agent.as_ref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "agent_unavailable",
    ))?;
    let reply = agent
        .meeting_reply(&identity, &input.question, context.text())
        .await
        .map_err(agent_error)?;
    Ok(Json(json!({ "reply": reply })))
}

#[derive(Deserialize)]
struct MeetingAnalysisOptions {
    #[serde(default)]
    speaker_hints: bool,
    #[serde(default)]
    include_title: bool,
    #[serde(default)]
    include_debrief: bool,
    #[serde(default)]
    detailed: bool,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RecapInput {
    Original(vox_shared::meetings::AnalysisRequest),
    Named {
        request: vox_shared::meetings::AnalysisRequest,
        display_names: std::collections::HashMap<String, String>,
    },
}

async fn analyze_meeting(
    State(state): State<AppState>,
    Tenant(_): Tenant,
    Query(options): Query<MeetingAnalysisOptions>,
    Json(body): Json<RecapInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = state.agent.as_ref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "agent_unavailable",
    ))?;
    let (input, names) = match body {
        RecapInput::Original(input) => (input, Default::default()),
        RecapInput::Named {
            request,
            display_names,
        } => (request, display_names),
    };
    let (analysis, title, debrief) = if options.detailed {
        let (analysis, title, debrief) = agent
            .detailed_recap(&input, options.speaker_hints, &names)
            .await
            .map_err(agent_error)?;
        (analysis, title, Some(debrief))
    } else if options.include_debrief {
        let (analysis, title, debrief) = agent
            .analyze_meeting_with_debrief(&input)
            .await
            .map_err(agent_error)?;
        (analysis, title, Some(debrief))
    } else {
        let (analysis, title) = agent.analyze_meeting(&input).await.map_err(agent_error)?;
        (analysis, title, None)
    };
    let mut value = json!(analysis);
    if let Some(debrief) = debrief {
        value["debrief"] = debrief;
    }
    if options.include_title
        && let Some(title) = title
    {
        value["suggested_title"] = json!(title);
    }
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlueprintInput {
    message: String,
    blueprint: vox_core::agent::blueprint::Context,
}

async fn saved_sheets(
    State(s): State<AppState>,
    Tenant(t): Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(s.service.saved_sheets(t).await?))
}
async fn open_sheet(
    State(s): State<AppState>,
    Tenant(t): Tenant,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(s.service.open_sheet(t, id).await?))
}
#[derive(Deserialize)]
struct DeleteSheet {
    revision: i64,
}
async fn delete_sheet(
    State(s): State<AppState>,
    Tenant(t): Tenant,
    Path(id): Path<Uuid>,
    Query(q): Query<DeleteSheet>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(s.service.delete_sheet(t, id, q.revision).await?))
}
async fn save_sheet(
    State(s): State<AppState>,
    Tenant(t): Tenant,
    Json(input): Json<vox_core::connections::blueprints::SaveSheet>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(s.service.save_sheet(t, input).await?))
}

async fn blueprint_chat(
    State(state): State<AppState>,
    Tenant(_): Tenant,
    Json(input): Json<BlueprintInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = state.agent.as_ref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "agent_unavailable",
    ))?;
    agent
        .blueprint_reply(&input.message, input.blueprint)
        .await
        .map(Json)
        .map_err(agent_error)
}

async fn agent_chat(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<ChatInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = state.agent.as_ref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "agent_unavailable",
    ))?;
    let mut connectors = ConnectorTurn::new(&state.service, tenant, input.activity_source).await?;
    connectors.meetings_only = input.meetings_only;
    if input.uses_memory() {
        connectors.enable_chat_memory().await;
    }
    if let Some(zone) = input.timezone {
        let day = state.service.meeting_local_day(&zone).await?;
        connectors.set_clock(zone, day);
    }
    let reply = agent
        .chat(
            &input.message,
            &Rule::agent_dispatch(),
            Some(&connectors),
            |step| {
                state.service.publish_agent_trace(tenant, step);
            },
        )
        .await
        .map_err(agent_error)?;
    let mut result = json!({ "reply": reply, "references": connectors.references() });
    connectors.attach_memory_result(&mut result);
    Ok(Json(result))
}

fn agent_error(err: AgentError) -> ApiError {
    match err {
        AgentError::InvalidMessage => ApiError(StatusCode::BAD_REQUEST, "invalid_message"),
        AgentError::Denied => ApiError(StatusCode::FORBIDDEN, "agent_denied"),
        AgentError::Busy => ApiError(StatusCode::SERVICE_UNAVAILABLE, "agent_busy"),
        AgentError::ToolLimit | AgentError::Upstream => {
            ApiError(StatusCode::BAD_GATEWAY, "agent_failed")
        }
    }
}

async fn invoke_connector_function(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path((provider, function_id)): Path<(Provider, String)>,
    Json(arguments): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let function = provider
        .functions()
        .into_iter()
        .find(|function| function.id == function_id)
        .ok_or(ConnectionError::NotFound)?;
    let result = state
        .service
        .invoke_connector_function(tenant, provider, function.id, arguments)
        .await?;
    state.service.publish_agent_trace(
        tenant,
        AgentTrace::Invoke {
            module: provider.module(),
            capability: function.id,
            from_agent: false,
        },
    );
    Ok(Json(result))
}

async fn oauth_start(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(provider): Path<Provider>,
) -> Result<Json<OAuthLink>, ApiError> {
    Ok(Json(
        state.service.begin_oauth_link(tenant, provider).await?,
    ))
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    scope: Option<String>,
    code: Option<String>,
}

async fn fold_start(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(state.service.fold_start(tenant).await?))
}
async fn fold_status(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(state.service.fold_status(tenant).await?))
}
async fn fold_disconnect(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
) -> Result<StatusCode, ApiError> {
    state.service.fold_disconnect(tenant).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn fold_sync(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({"changed":state.service.fold_sync(tenant).await?}),
    ))
}
async fn fold_callback(State(state): State<AppState>, Query(query): Query<Callback>) -> Response {
    callback_response(
        "Fold",
        state
            .service
            .fold_callback(&query.state, query.code.as_deref())
            .await,
    )
}

async fn spotify_callback(
    State(state): State<AppState>,
    Query(query): Query<Callback>,
) -> Response {
    oauth_callback(state, query, false).await
}

async fn google_callback(State(state): State<AppState>, Query(query): Query<Callback>) -> Response {
    oauth_callback(state, query, true).await
}

async fn oauth_callback(state: AppState, query: Callback, google: bool) -> Response {
    let provider = if google { "Google" } else { "Spotify" };
    let result = state
        .service
        .oauth_callback(
            google,
            &query.state,
            query.code.as_deref(),
            query.scope.as_deref(),
        )
        .await;
    callback_response(provider, result)
}

async fn steam_callback(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    callback_response("Steam", state.service.steam_callback(query).await)
}

fn callback_response(provider: &str, result: vox_core::connections::Result<()>) -> Response {
    let (status, heading) = if result.is_ok() {
        (StatusCode::OK, format!("{provider} connected"))
    } else {
        (
            StatusCode::BAD_REQUEST,
            format!("{provider} setup could not be completed"),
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

async fn oauth_status(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path((provider, setup)): Path<(Provider, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({ "status": state.service.oauth_link_status(tenant, provider, setup).await? }),
    ))
}

async fn oauth_cancel(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path((provider, setup)): Path<(Provider, Uuid)>,
) -> Result<StatusCode, ApiError> {
    state
        .service
        .cancel_oauth_link(tenant, provider, setup)
        .await?;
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

#[derive(Deserialize)]
struct DevRevLink {
    pat: String,
}

async fn devrev_link(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<DevRevLink>,
) -> Result<Json<vox_core::connections::ConnectedAccount>, ApiError> {
    let account = state.service.link_devrev(tenant, &input.pat).await?;
    if let Err(error) = state.service.start_sync(tenant, account.instance_id).await {
        tracing::debug!(%error, "DevRev initial sync was not queued");
    }
    Ok(Json(account))
}

async fn github_link(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<DevRevLink>,
) -> Result<Json<vox_core::connections::ConnectedAccount>, ApiError> {
    Ok(Json(state.service.link_github(tenant, &input.pat).await?))
}

#[derive(Deserialize)]
struct RepositorySelection {
    selected: Vec<String>,
}

async fn github_repositories(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(instance): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        state.service.github_repositories(tenant, instance).await?,
    ))
}

async fn set_github_repositories(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(instance): Path<Uuid>,
    Json(input): Json<RepositorySelection>,
) -> Result<StatusCode, ApiError> {
    state
        .service
        .set_github_repositories(tenant, instance, input.selected)
        .await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct ImportFile {
    contents: String,
}

async fn import_file(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(provider): Path<Provider>,
    Json(input): Json<ImportFile>,
) -> Result<StatusCode, ApiError> {
    state
        .service
        .start_import(tenant, provider, input.contents)
        .await?;
    Ok(StatusCode::ACCEPTED)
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
        .nest("/v1/connector-accounts/memory", memory::routes())
        .route("/health/ready", get(ready))
        .route("/v1/connector-accounts/kram", post(record_kram))
        .route(
            "/v1/connector-accounts/kram/actions",
            get(actions).post(configure_actions),
        )
        .route("/v1/connector-accounts/kram/ticket", post(widget_ticket))
        .route("/v1/connector-accounts/kram/finish", post(finish_action))
        .route("/v1/connector-accounts/home/widgets", post(home::widgets))
        .route(
            "/v1/connector-accounts/home",
            post(home::render).layer(Extension(home::Planner::new())),
        )
        .route("/v1/mcp/meetings", post(meeting_mcp::handle))
        .route("/v1/mcp/devrev", post(meeting_mcp::devrev))
        .route("/v1/connector-accounts", get(accounts))
        .route("/v1/connector-accounts/topology", get(topology))
        .route("/v1/connector-accounts/snapshot", get(connections_snapshot))
        .route(
            "/v1/connector-accounts/{provider}/runs",
            get(connector_runs),
        )
        .route(
            "/v1/connector-accounts/{provider}/contract",
            post(save_connector_contract),
        )
        .route(
            "/v1/connector-accounts/agent/phone",
            get(phone_setup::status).post(phone_setup::update),
        )
        .route("/v1/me/desktop-voice/sessions", post(issue_desktop_voice))
        .route("/internal/voice/desktop", post(redeem_desktop_voice))
        .route("/internal/voice/identity", post(phone_identity))
        .route(
            "/v1/connector-accounts/agent/identity",
            get(get_identity).post(save_identity),
        )
        .route("/v1/connector-accounts/agent/chat", post(agent_chat))
        .route(
            "/v1/connector-accounts/tasks",
            get(task_list::list).post(create_task),
        )
        .route(
            "/v1/connector-accounts/tasks/from-meeting/{id}",
            post(review_actions),
        )
        .route("/v1/connector-accounts/tasks/{id}", post(change_task))
        .route(
            "/v1/connector-accounts/meetings/access",
            get(get_meeting_access).post(set_meeting_access),
        )
        .route("/v1/connector-accounts/meetings/ask", post(ask_meeting))
        .route(
            "/v1/connector-accounts/meetings/records",
            get(list_meetings)
                .post(save_meeting)
                .layer(DefaultBodyLimit::max(20 * 1024 * 1024)),
        )
        .route(
            "/v1/connector-accounts/meetings/records/{id}",
            get(get_meeting).patch(rename_meeting),
        )
        .route(
            "/v1/connector-accounts/meetings/excerpt",
            post(meeting_excerpt),
        )
        .route(
            "/v1/connector-accounts/meetings/transcriptions/chunk",
            post(meeting_transcription::chunk),
        )
        .route(
            "/v1/connector-accounts/meetings/transcriptions",
            post(meeting_transcription::submit).delete(meeting_transcription::remove),
        )
        .route(
            "/v1/connector-accounts/meetings/transcriptions/status",
            post(meeting_transcription::poll),
        )
        .route(
            "/v1/connector-accounts/meetings/transcriptions/translate",
            post(meeting_transcription::translate),
        )
        .route(
            "/v1/connector-accounts/meetings/analyze",
            post(analyze_meeting).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(
            "/v1/connector-accounts/module-links",
            get(list_module_links).post(create_module_link),
        )
        .route(
            "/v1/connector-accounts/module-links/{id}",
            axum::routing::delete(delete_module_link),
        )
        .merge(timeline_api::routes())
        .route("/v1/canvas/activity", get(activity_socket::connect))
        .route("/v1/connector-accounts/{provider}/start", post(oauth_start))
        .route("/v1/connector-accounts/fold/start", post(fold_start))
        .route(
            "/v1/connector-accounts/fold/status",
            get(fold_status).delete(fold_disconnect),
        )
        .route("/v1/connector-accounts/fold/refresh", post(fold_sync))
        .route(vox_core::connections::fold::CALLBACK, get(fold_callback))
        .route(CALLBACK, get(spotify_callback))
        .route(REGISTERED_SPOTIFY_CALLBACK, get(spotify_callback))
        .route(GOOGLE_CALLBACK, get(google_callback))
        .route(STEAM_CALLBACK, get(steam_callback))
        .route("/v1/connector-accounts/github/link", post(github_link))
        .route(
            "/v1/connector-accounts/{instance}/github-repositories",
            get(github_repositories).post(set_github_repositories),
        )
        .route("/v1/connector-accounts/devrev/link", post(devrev_link))
        .route(
            "/v1/connector-accounts/{provider}/setup/{setup}",
            get(oauth_status).delete(oauth_cancel),
        )
        .route(
            "/v1/connector-accounts/playstation/link",
            post(playstation_link),
        )
        .route("/v1/connector-accounts/{instance}/sync", post(sync))
        .layer(DefaultBodyLimit::max(12 * 1024))
        .route(
            "/v1/connector-accounts/agent/blueprint",
            post(blueprint_chat).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/v1/connector-accounts/blueprints",
            get(saved_sheets)
                .post(save_sheet)
                .layer(DefaultBodyLimit::max(
                    vox_core::connections::blueprints::MAX_BYTES,
                )),
        )
        .route(
            "/v1/connector-accounts/blueprints/calendar",
            post(blueprint_views::calendar).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/connector-accounts/blueprints/memory",
            post(blueprint_views::memory).layer(DefaultBodyLimit::max(8192)),
        )
        .route(
            "/v1/connector-accounts/blueprints/briefing",
            post(blueprint_views::read).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/connector-accounts/blueprints/task",
            post(blueprint_views::task).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/connector-accounts/blueprints/{id}",
            get(open_sheet).delete(delete_sheet),
        )
        .route(
            "/internal/voice/reply",
            post(voice_reply).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/v1/connector-accounts/{provider}/import",
            post(import_file).layer(DefaultBodyLimit::max(48 * 1024 * 1024)),
        )
        .route(
            "/v1/connector-accounts/{provider}/functions/{function}",
            post(invoke_connector_function).layer(DefaultBodyLimit::max(48 * 1024 * 1024)),
        )
        .layer(middleware::map_response(no_store))
        .layer(Extension(Routes::<Uuid>::default()))
        .layer(Extension(Routes::<MeetingReader>::default()))
        .layer(Extension(Routes::<timeline_api::TimelineRoute>::default()))
        .layer(Extension(Routes::<vox_core::tasks::TaskReader>::default()))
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

async fn connect_storage(admin: &str, runtime: &str) -> vox_connections::Result<StorageHost> {
    for delay in [1, 2, 4, 8] {
        match StorageHost::connect(admin, runtime).await {
            Err(vox_connections::StorageError::Backend) => {
                eprintln!("Storage connection unavailable during startup; retrying in {delay}s");
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            result => return result,
        }
    }
    StorageHost::connect(admin, runtime).await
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
        if ![CALLBACK, REGISTERED_SPOTIFY_CALLBACK].contains(&parsed.path())
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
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
        Some(vox_core::connections::playstation_login::browser_client()?)
    };
    let google = if let Ok(callback) = env::var("GOOGLE_CONNECTOR_REDIRECT_URI") {
        let url = url::Url::parse(&callback)?;
        if url.scheme() != "https"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != GOOGLE_CALLBACK
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(
                "GOOGLE_CONNECTOR_REDIRECT_URI must be the HTTPS Google connector callback".into(),
            );
        }
        Some((
            google::Client::new(
                &required("GOOGLE_CLIENT_ID")?,
                &required("GOOGLE_CLIENT_SECRET")?,
            )?,
            url,
        ))
    } else {
        None
    };
    let gmail = env::var("VOX_GMAIL_ENABLED").as_deref() == Ok("true");
    let devrev = if env::var("VOX_DEVREV_ENABLED").as_deref() == Ok("true") {
        Some(devrev::Client::new()?)
    } else {
        None
    };
    let steam = if let Ok(callback) = env::var("STEAM_CONNECTOR_REDIRECT_URI") {
        let url = url::Url::parse(&callback)?;
        if url.scheme() != "https"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != STEAM_CALLBACK
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(
                "STEAM_CONNECTOR_REDIRECT_URI must be the HTTPS Steam connector callback".into(),
            );
        }
        Some((steam::Client::new(&required("STEAM_WEB_API_KEY")?)?, url))
    } else {
        None
    };
    let agent = Agent::from_env()?.map(Arc::new);
    let mut storage = connect_storage(&admin, &runtime).await?;
    if let Ok(bucket) = env::var("VOX_BLUEPRINT_BUCKET")
        && !bucket.trim().is_empty()
    {
        let bucket = object_store::aws::AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .build()?;
        storage.enable_blueprints(Arc::new(bucket)).await?;
    } else if env::var("VOX_BLUEPRINT_STORAGE").as_deref() == Ok("postgres") {
        storage.enable_database_blueprints().await?;
    } else {
        eprintln!(
            "Blueprint storage unavailable. Configure VOX_BLUEPRINT_STORAGE or VOX_BLUEPRINT_BUCKET."
        );
    }
    vox_core::timeline::Timeline::initialize(&storage).await?;
    vox_core::finance::Finance::initialize(&storage).await?;
    vox_core::meetings::Meetings::initialize(&storage).await?;
    vox_core::tasks::Tasks::initialize(&storage).await?;
    vox_core::kram::initialize(&storage).await?;
    vox_core::connections::playstation_history::initialize(&storage).await?;
    storage.provision(&github::manifest()).await?;
    storage.provision(&devrev::manifest()).await?;
    let mut service = ConnectionService::new(storage, &key, spotify, playstation)?;
    if env::var("VOX_MEMORY_ENABLED").as_deref() == Ok("1") {
        service = service.enable_memory().await?;
        if agent.is_some() && env::var("VOX_MEMORY_CHAT_ENABLED").as_deref() == Ok("1") {
            service = service.with_memory_chat();
            if let Some(ids) = env::var_os("VOX_MEMORY_PILOT_ACCOUNTS") {
                service = service
                    .with_memory_pilot(ids.to_str().ok_or("Invalid memory pilot configuration")?)?;
            }
            if env::var("VOX_MEMORY_VOICE_ENABLED").as_deref() == Ok("1") {
                service = service.with_memory_voice();
            }
        }
    }
    if let Ok(public) = env::var("VOX_KRAM_PUBLIC_KEY")
        && !public.trim().is_empty()
    {
        service = service.with_kram_key(&public, &key)?;
    } else {
        eprintln!("Actions writes disabled. Configure VOX_KRAM_PUBLIC_KEY.");
    }
    let service = Arc::new(
        service
            .with_task_agent(agent.clone())
            .with_more_providers(google, gmail, devrev)
            .with_activity_providers(github::Client::new()?, steam),
    );
    service.watch_memory_pilot();
    service.watch_task_effort();
    tokio::spawn(Arc::clone(&service).poll_fold());
    tokio::spawn(Arc::clone(&service).poll_daily_connectors());
    tokio::spawn(Arc::clone(&service).poll_module_links());
    let transcriber = env::var("ASSEMBLY_AI_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .map(|api_key| {
            let transcriber = vox_core::meetings::transcription::Transcriber::new(api_key, &key)?;
            let gemini_key = env::var("VOX_MEETINGS_GEMINI_API_KEY")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| env::var("GEMINI_API_KEY").ok());
            Ok::<_, reqwest::Error>(Arc::new(match gemini_key {
                Some(gemini_key) => transcriber.with_translation(gemini_key),
                None => transcriber,
            }))
        })
        .transpose()?;
    let state = AppState {
        service,
        gemini: env::var("VOX_MEETINGS_GEMINI_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| env::var("GEMINI_API_KEY").ok())
            .filter(|k| !k.trim().is_empty())
            .map(vox_core::meetings::transcription::gemini::Gemini::new)
            .transpose()?
            .map(Arc::new),
        transcriber,
        agent,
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
    activity_socket::start_http3(state.clone()).await?;
    axum::serve(listener, app(state)).await?;
    Ok(())
}
