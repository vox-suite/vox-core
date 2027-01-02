use super::*;
use vox_core::connections::memory::*;

impl From<WriteError> for ApiError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Duplicate => Self(StatusCode::CONFLICT, "duplicate_memory"),
            WriteError::Full => Self(StatusCode::CONFLICT, "memory_limit"),
            WriteError::Storage(vox_connections::StorageError::OperationConflict) => {
                Self(StatusCode::CONFLICT, "operation_reused")
            }
            WriteError::Storage(vox_connections::StorageError::Conflict) => {
                Self(StatusCode::CONFLICT, "stale_memory")
            }
            WriteError::Storage(e) => e.into(),
        }
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/feedback", post(feedback))
        .route("/access", get(access).post(settings))
        .route("/items", get(list).post(add))
        .route("/items/{id}", get(item).post(edit))
        .route("/items/{id}/forget", post(forget))
        .route("/reset", post(reset))
        .layer(DefaultBodyLimit::max(16 * 1024))
}
async fn feedback(
    State(s): State<AppState>,
    Tenant(owner): Tenant,
    body: Result<Json<Feedback>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(input) = body.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_input"))?;
    s.service.memory(owner)?.rate(input).await?;
    Ok(Json(json!({"accepted":true})))
}
async fn access(
    State(s): State<AppState>,
    Tenant(owner): Tenant,
) -> Result<Json<Policy>, ApiError> {
    Ok(Json(s.service.memory(owner)?.access().await?))
}
async fn list(
    State(s): State<AppState>,
    Tenant(owner): Tenant,
    Query(page): Query<Page>,
) -> Result<Json<Listing>, ApiError> {
    Ok(Json(s.service.memory(owner)?.list(page).await?))
}
async fn item(
    State(s): State<AppState>,
    Tenant(owner): Tenant,
    Path(id): Path<Uuid>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(s.service.memory(owner)?.get(id).await?))
}

macro_rules! mutation {
    ($name:ident,$input:ty,$action:ident $(,$id:ident)?)=>{
        async fn $name(State(s):State<AppState>,Tenant(owner):Tenant,$(Path($id):Path<Uuid>,)?
            body:Result<Json<Write<$input>>,axum::extract::rejection::JsonRejection>
        )->Result<Json<Outcome>,ApiError>{
            // Do not echo private values in deserialization errors.
            let Json(input)=body.map_err(|_|ApiError(StatusCode::BAD_REQUEST,"invalid_input"))?;
            Ok(Json(s.service.memory(owner)?.apply(Mutation::$action($($id,)? input)).await?))
        }
    }
}
mutation!(settings, Settings, Settings);
mutation!(add, Create, Add);
mutation!(edit, Update, Edit, id);
mutation!(forget, Delete, Forget, id);
mutation!(reset, Clear, Reset);

#[cfg(test)]
#[path = "memory_test.rs"]
mod tests;
