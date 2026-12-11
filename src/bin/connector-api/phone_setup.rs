use super::*;

pub(super) async fn status(user: SupabaseUser) -> Json<serde_json::Value> {
    let pending = user.new_phone.filter(|s| !s.is_empty());
    let verified = user.phone.filter(|_| user.phone_confirmed_at.is_some());
    let suffix = |number: String| {
        number
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>()
    };
    Json(json!({"verified":verified.map(suffix), "pending":pending.map(suffix)}))
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum PhoneUpdate {
    Start { number: String },
    Confirm { code: String },
}

pub(super) async fn update(
    State(state): State<AppState>,
    user: SupabaseUser,
    headers: axum::http::HeaderMap,
    Json(input): Json<PhoneUpdate>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request = match input {
        PhoneUpdate::Start { number } => {
            let digits = number.strip_prefix('+').unwrap_or("");
            if digits.is_empty()
                || digits.len() > 15
                || digits.starts_with('0')
                || !digits.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_number"));
            }
            if state.service.phone_link_conflicts(user.id, &number).await? {
                return Err(ApiError(StatusCode::CONFLICT, "number_in_use"));
            }
            state
                .auth_client
                .put(state.auth_user_url.clone())
                .json(&json!({"phone":number}))
        }
        PhoneUpdate::Confirm { code } => {
            if !(4..=10).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_code"));
            }
            let phone = user
                .new_phone
                .filter(|p| !p.is_empty())
                .ok_or(ApiError(StatusCode::CONFLICT, "no_pending_phone"))?;
            if state.service.phone_link_conflicts(user.id, &phone).await? {
                return Err(ApiError(StatusCode::CONFLICT, "number_in_use"));
            }
            let url = state
                .auth_user_url
                .join("verify")
                .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable"))?;
            state
                .auth_client
                .post(url)
                .json(&json!({"phone":phone,"token":code,"type":"phone_change"}))
        }
    };
    let auth = headers
        .get(header::AUTHORIZATION)
        .ok_or(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"))?;
    let response = request
        .header(header::AUTHORIZATION, auth)
        .header("apikey", state.auth_key.as_ref())
        .send()
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable"))?;
    if !response.status().is_success() {
        return Err(ApiError(response.status(), "phone_verification_failed"));
    }
    Ok(Json(json!({"ok":true})))
}
