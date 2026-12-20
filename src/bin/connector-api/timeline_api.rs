use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, patch, post},
};
use serde_json::Value;
use uuid::Uuid;
use vox_core::{
    activity::AgentTrace,
    timeline::{self, CreateEvent, DaysQuery, Query, TimelineReader, UpdateEvent},
};

use super::read_session::{self, Routes};
use super::{ApiError, AppState, Tenant};
use std::sync::{Arc, Mutex};

pub(super) fn routes() -> Router<AppState> {
    Router::new().nest(
        "/v1/connector-accounts/timeline",
        Router::new()
            .route("/groups", get(groups))
            .route("/event-types", get(types))
            .route("/events/query", post(query))
            .route("/events/days", post(days))
            .route("/events/counts", post(counts))
            .route("/events/amounts", post(amounts))
            .route("/events/{id}/transaction", get(transaction))
            .route("/events", post(create))
            .route("/events/{id}", patch(update).delete(delete)),
    )
}

async fn amounts(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(ids): Json<Vec<Uuid>>,
) -> Result<([(&'static str, &'static str); 1], Json<Value>), ApiError> {
    let amounts = state
        .service
        .finance()
        .transaction_amounts(tenant, &ids)
        .await?;
    Ok((
        [("cache-control", "private, no-store")],
        Json(serde_json::json!(amounts)),
    ))
}

async fn transaction(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(id): Path<Uuid>,
) -> Result<([(&'static str, &'static str); 1], Json<Value>), ApiError> {
    let details = state
        .service
        .finance()
        .transaction_details(tenant, id)
        .await?;
    Ok(([("cache-control", "private, no-store")], Json(details)))
}

async fn groups(State(state): State<AppState>, Tenant(_): Tenant) -> Json<Value> {
    Json(state.service.timeline().groups())
}

async fn types(State(state): State<AppState>, Tenant(_): Tenant) -> Json<Value> {
    Json(state.service.timeline().types())
}

#[derive(Clone)]
pub(super) struct TimelineRoute {
    reader: TimelineReader,
    links: Arc<Mutex<Option<Vec<Uuid>>>>,
}

enum View {
    Events(Query),
    Days(DaysQuery),
    Counts(DaysQuery),
}
impl View {
    async fn fetch(&self, reader: &TimelineReader, links: &[Uuid]) -> Result<Value, ApiError> {
        Ok(match self {
            Self::Events(q) => reader.query(q.clone(), links).await?,
            Self::Days(q) => reader.days(q.clone(), links).await?,
            Self::Counts(q) => reader.counts(q.clone(), links).await?,
        })
    }
}

async fn read(
    state: &AppState,
    routes: &Routes<TimelineRoute>,
    headers: &HeaderMap,
    view: View,
) -> Result<Json<Value>, ApiError> {
    let service = &state.service;
    let log = matches!(view, View::Events(_));
    let (tenant, result) = read_session::read(
        state,
        routes,
        headers,
        |tenant| async move {
            Ok(TimelineRoute {
                reader: service.timeline().reader(tenant).await?,
                links: Default::default(),
            })
        },
        |route| async move {
            let tenant = route.reader.tenant();
            let module_links = service.module_links();
            let current = module_links.timeline_inputs(tenant);
            let hint = route.links.lock().ok().and_then(|v| v.clone());
            // Overlap the scan with the live source check. Discard the entire
            // page (including counts and cursor) if any source changed.
            let links = if let Some(ids) = hint {
                let (links, page) = tokio::join!(current, view.fetch(&route.reader, &ids));
                let links = links?;
                if ids == links {
                    return Ok((tenant, page?));
                }
                links
            } else {
                current.await?
            };
            if let Ok(mut hint) = route.links.lock() {
                *hint = Some(links.clone());
            }
            Ok((tenant, view.fetch(&route.reader, &links).await?))
        },
    )
    .await?;
    if log {
        log_call(state, tenant, timeline::FETCH_ENTRIES);
    }
    Ok(Json(result))
}

async fn query(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<TimelineRoute>>,
    headers: HeaderMap,
    Json(input): Json<Query>,
) -> Result<Json<Value>, ApiError> {
    read(&state, &routes, &headers, View::Events(input)).await
}

async fn days(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<TimelineRoute>>,
    headers: HeaderMap,
    Json(input): Json<DaysQuery>,
) -> Result<Json<Value>, ApiError> {
    read(&state, &routes, &headers, View::Days(input)).await
}

async fn counts(
    State(state): State<AppState>,
    Extension(routes): Extension<Routes<TimelineRoute>>,
    headers: HeaderMap,
    Json(input): Json<DaysQuery>,
) -> Result<Json<Value>, ApiError> {
    read(&state, &routes, &headers, View::Counts(input)).await
}
async fn create(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<CreateEvent>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let entry = state.service.timeline().create(tenant, input).await?;
    log_call(&state, tenant, timeline::CREATE_ENTRY);
    Ok((StatusCode::CREATED, Json(entry)))
}

async fn update(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateEvent>,
) -> Result<StatusCode, ApiError> {
    state.service.timeline().update(tenant, id, input).await?;
    log_call(&state, tenant, timeline::UPDATE_ENTRY);
    Ok(StatusCode::NO_CONTENT)
}

fn log_call(state: &AppState, tenant: Uuid, capability: &'static str) {
    state.service.publish_agent_trace(
        tenant,
        AgentTrace::Invoke {
            module: timeline::MODULE,
            capability,
            from_agent: false,
        },
    );
}

async fn delete(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let links = state.service.module_links().timeline_inputs(tenant).await?;
    state.service.timeline().delete(tenant, id, &links).await?;
    Ok(StatusCode::NO_CONTENT)
}
