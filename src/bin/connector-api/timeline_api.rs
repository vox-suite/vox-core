use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, patch, post},
};
use serde_json::Value;
use uuid::Uuid;
use vox_core::timeline::{CreateEvent, DaysQuery, Query, UpdateEvent};

use super::{ApiError, AppState, Tenant};

pub(super) fn routes() -> Router<AppState> {
    Router::new().nest(
        "/v1/connector-accounts/timeline",
        Router::new()
            .route("/groups", get(groups))
            .route("/event-types", get(types))
            .route("/events/query", post(query))
            .route("/events/days", post(days))
            .route("/events/counts", post(counts))
            .route("/events", post(create))
            .route("/events/{id}", patch(update).delete(delete)),
    )
}

async fn groups(State(state): State<AppState>, Tenant(_): Tenant) -> Json<Value> {
    Json(state.service.timeline().groups())
}

async fn types(State(state): State<AppState>, Tenant(_): Tenant) -> Json<Value> {
    Json(state.service.timeline().types())
}

async fn query(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<Query>,
) -> Result<Json<Value>, ApiError> {
    let links = state.service.module_links().timeline_inputs(tenant).await?;
    Ok(Json(
        state
            .service
            .timeline()
            .query(tenant, input, &links)
            .await?,
    ))
}

async fn days(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<DaysQuery>,
) -> Result<Json<Value>, ApiError> {
    let links = state.service.module_links().timeline_inputs(tenant).await?;
    Ok(Json(
        state.service.timeline().days(tenant, input, &links).await?,
    ))
}

async fn counts(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<DaysQuery>,
) -> Result<Json<Value>, ApiError> {
    let links = state.service.module_links().timeline_inputs(tenant).await?;
    Ok(Json(
        state
            .service
            .timeline()
            .counts(tenant, input, &links)
            .await?,
    ))
}

async fn create(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<CreateEvent>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(state.service.timeline().create(tenant, input).await?),
    ))
}

async fn update(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateEvent>,
) -> Result<StatusCode, ApiError> {
    state.service.timeline().update(tenant, id, input).await?;
    Ok(StatusCode::NO_CONTENT)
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
