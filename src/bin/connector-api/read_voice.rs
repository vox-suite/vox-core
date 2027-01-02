use super::*;

impl VoiceTurn {
    fn accepts_preparation(&self, id: Uuid, owner: Option<Uuid>, headers: &HeaderMap) -> bool {
        self.desktop_session == Some(id)
            && self.blueprint.is_none()
            && owner.is_some()
            && headers.get(header::ACCEPT).and_then(|h| h.to_str().ok())
                == Some("application/x-ndjson")
    }
}

pub(super) async fn receive(
    state: &AppState,
    headers: &HeaderMap,
    request: axum::extract::Request,
) -> Result<(VoiceTurn, Option<Uuid>, u128, Option<Uuid>), ApiError> {
    // An authenticated Bridge can open the request while STT is running.
    // Headers identify one call. Only a complete, matching JSON body can
    // invoke the agent. There is no cache or shared state across turns.
    use axum::extract::FromRequest;
    let early = headers
        .get("x-vox-desktop")
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_voice_session"))
        })
        .transpose()?;
    let service = &state.service;
    let lookup = |id| async move {
        let started = std::time::Instant::now();
        let owner = service.active_desktop_owner(id).await?;
        Ok::<_, ApiError>((owner, started.elapsed().as_millis()))
    };
    let read = async {
        Json::<VoiceTurn>::from_request(request, state)
            .await
            .map(|Json(turn)| turn)
            .map_err(|err| ApiError(err.status(), "invalid_voice_turn"))
    };
    let (turn, owner, lookup_ms) = if let Some(id) = early {
        let (turn, (owner, ms)) = tokio::time::timeout(Duration::from_secs(7), async {
            tokio::try_join!(read, lookup(id))
        })
        .await
        .map_err(|_| ApiError(StatusCode::REQUEST_TIMEOUT, "voice_turn_timeout"))??;
        if !turn.accepts_preparation(id, owner, headers) {
            return Err(ApiError(StatusCode::FORBIDDEN, "desktop_session_required"));
        }
        (turn, owner, ms)
    } else {
        let turn = read.await?;
        let (owner, ms) = match turn.desktop_session {
            Some(id) => lookup(id).await?,
            None => (None, 0),
        };
        (turn, owner, ms)
    };
    Ok((turn, owner, lookup_ms, early))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_only_applies_to_the_same_active_stream() {
        let session = Uuid::from_u128(4);
        let other = Uuid::from_u128(5);
        let owner = Some(Uuid::from_u128(6));
        let mut headers = HeaderMap::new();
        let mut turn: VoiceTurn = serde_json::from_value(json!({
            "transcript":"hello", "history":[], "desktop_session":session
        }))
        .unwrap();
        assert!(!turn.accepts_preparation(session, owner, &headers));
        headers.insert(header::ACCEPT, "application/x-ndjson".parse().unwrap());
        assert!(turn.accepts_preparation(session, owner, &headers));
        assert!(!turn.accepts_preparation(session, None, &headers));
        assert!(!turn.accepts_preparation(other, owner, &headers));
        turn.desktop_session = None;
        assert!(!turn.accepts_preparation(session, owner, &headers));
    }
}
