use super::{ApiError, AppState, Tenant};
use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
};
use serde::Deserialize;
use serde_json::{Value, json};
use vox_core::meetings::transcription::{
    Error, MAX_TRACK_BYTES, Progress, TranscribeTrack, Transcriber, TranslateTranscript,
};

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        match error {
            Error::InvalidTicket => Self(StatusCode::NOT_FOUND, "unknown_transcription"),
            Error::Busy => Self(StatusCode::TOO_MANY_REQUESTS, "transcription_busy"),
            Error::Provider => Self(StatusCode::BAD_GATEWAY, "transcription_unavailable"),
            Error::InvalidTracks => Self(StatusCode::BAD_REQUEST, "invalid_transcription_tracks"),
        }
    }
}

fn provider(state: &AppState) -> Result<&Transcriber, ApiError> {
    vox_core::modules::spec(vox_core::meetings::MODULE)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "meetings_unavailable"))?
        .function::<TranscribeTrack>()?;
    state.transcriber.as_deref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "transcription_unavailable",
    ))
}

pub(super) async fn submit(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("audio/wav")
    {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE, "expected_wav"));
    }
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(ApiError(
            StatusCode::LENGTH_REQUIRED,
            "audio_length_required",
        ))?;
    if length <= 44 || length > MAX_TRACK_BYTES {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_audio_size",
        ));
    }
    let ticket = provider(&state)?
        .submit(
            tenant,
            length,
            reqwest::Body::wrap_stream(body.into_data_stream()),
        )
        .await?;
    Ok(Json(json!({ "ticket": ticket })))
}

#[derive(Deserialize)]
pub(super) struct Ticket {
    ticket: String,
}

pub(super) async fn poll(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<Ticket>,
) -> Result<Json<Progress>, ApiError> {
    Ok(Json(
        provider(&state)?.progress(tenant, &input.ticket).await?,
    ))
}

pub(super) async fn remove(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<Ticket>,
) -> Result<StatusCode, ApiError> {
    provider(&state)?.remove(tenant, &input.ticket).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct Tracks {
    tickets: Vec<String>,
}

pub(super) async fn translate(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(input): Json<Tracks>,
) -> Result<Json<Value>, ApiError> {
    vox_core::modules::spec(vox_core::meetings::MODULE)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "meetings_unavailable"))?
        .function::<TranslateTranscript>()?;
    let tracks = provider(&state)?.translate(tenant, &input.tickets).await?;
    Ok(Json(json!({ "tracks": tracks })))
}

pub(super) async fn chunk(
    State(state): State<AppState>,
    Tenant(_): Tenant,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    vox_core::modules::spec(vox_core::meetings::MODULE)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "meetings_unavailable"))?
        .function::<TranscribeTrack>()?;
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("audio/wav")
    {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE, "expected_wav"));
    }

    let provider = state.gemini.as_deref().ok_or(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "transcription_unavailable",
    ))?;
    let timed = headers.get("x-vox-word-times").is_some_and(|v| v == "1");
    Ok(Json(
        json!({"segments":provider.recognize(body,timed).await?, "max_clip_seconds":if timed{300}else{30}}),
    ))
}
