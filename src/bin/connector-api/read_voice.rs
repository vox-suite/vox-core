use super::*;
use futures_util::StreamExt;
use serde_json::Value;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
type Frames = mpsc::Receiver<Value>;
type Prepared = Option<(u128, Frames)>;

pub(super) fn start(
    agent: Arc<Agent>,
    service: Arc<ConnectionService>,
    tenant: Uuid,
    turn: VoiceTurn,
    session: Option<Uuid>,
    confirmation: Option<oneshot::Receiver<()>>,
    preview: Option<(usize, mpsc::Sender<Value>)>,
) -> Frames {
    // A draft has no consumer until confirmation. Leave room for a
    // multi-sentence answer to finish without blocking on its own deltas.
    let (tx, rx) = mpsc::channel(if preview.is_some() { 128 } else { 16 });
    tokio::spawn(async move {
        let stream = vox_core::agent::VoiceStream {
            tx: &tx,
            preview: preview.clone(),
            memory_turn: turn.memory.as_ref().map(|m| m.turn),
            session: if turn.memory.is_some() {
                turn.desktop_session
            } else {
                session
            },
            confirmation,
        };
        if let Ok(result) = agent
            .voice_stream(
                &turn.identity,
                &turn.history,
                &turn.transcript,
                Some((&service, tenant)),
                turn.workspace_v1,
                None,
                Some(stream),
            )
            .await
        {
            // Single-sentence replies and non-streamed answers may not have
            // an opening preview. Keep the complete reply as a fallback.
            if let Some((revision, out)) = preview
                && !tx.is_closed()
                && result.as_object().is_some_and(|o| o.len() == 1)
                && let Some(text) = result["reply"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 640)
            {
                let _ = out.try_send(json!({"preview":revision, "speech":text}));
            }
            let _ = tx.send(json!({"result":result})).await;
        }
    });
    rx
}

struct Draft {
    key: Value,
    started: Instant,
    confirm: oneshot::Sender<()>,
    frames: Frames,
}

impl Draft {
    fn commit(self, key: &Value) -> Prepared {
        if !matches_final(self.key, key) || (self.frames.is_closed() && self.frames.is_empty()) {
            return None;
        }
        // A pure text response may already be complete. Only dispatchers
        // need the signal. Neither text nor actions were visible before EOF.
        let _ = self.confirm.send(());
        Some((self.started.elapsed().as_millis(), self.frames))
    }
}

fn matches_final(mut draft: Value, confirmed: &Value) -> bool {
    if draft == *confirmed {
        return true;
    }
    // Normalize spacing and apostrophe typography. Keep case, numbers,
    // existing punctuation and symbols. STT can append a sentence terminator.
    let Some(text) = draft["transcript"].as_str() else {
        return false;
    };
    let Some(final_text) = confirmed["transcript"].as_str() else {
        return false;
    };
    let words = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace('’', "'")
    };
    let a = words(text);
    let b = words(final_text);
    if a != b
        && !(a.ends_with(char::is_alphanumeric) && b.strip_suffix(['.', '?', '!']) == Some(&a))
    {
        return false;
    }
    draft["transcript"] = confirmed["transcript"].clone();
    draft == *confirmed
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Frame {
    Draft(Value),
    Final(Value),
}

fn invalid() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_voice_turn")
}

// There is no cross-request cache. A revision, timeout, malformed body or
// disconnect drops both the private receiver and its dispatch gate.
async fn framed(
    body: axum::body::Body,
    id: Uuid,
    owner: Uuid,
    headers: &HeaderMap,
    mut launch: impl FnMut(VoiceTurn, oneshot::Receiver<()>) -> Frames,
) -> Result<(VoiceTurn, usize, Prepared), ApiError> {
    let mut input = body.into_data_stream();
    let mut buf = Vec::new();
    let mut total = 0;
    let mut count = 0;
    let mut draft: Option<Draft> = None;
    let mut confirmed = None;
    while let Some(bytes) = input.next().await {
        let bytes = bytes.map_err(|_| invalid())?;
        total += bytes.len();
        if total > 256 * 1024 {
            return Err(invalid());
        }
        buf.extend_from_slice(&bytes);
        while let Some(i) = buf.iter().position(|&b| b == b'\n') {
            if confirmed.is_some() {
                return Err(invalid());
            }
            let frame: Frame = serde_json::from_slice(&buf[..i]).map_err(|_| invalid())?;
            buf.drain(..=i);
            let (is_final, value) = match frame {
                Frame::Final(v) => (true, v),
                Frame::Draft(v) => (false, v),
            };
            let turn: VoiceTurn = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
            if !turn.accepts_preparation(id, Some(owner), headers) {
                return Err(ApiError(StatusCode::FORBIDDEN, "desktop_session_required"));
            }
            if is_final {
                confirmed = Some((turn, value));
            } else {
                count += 1;
                // Bridge reserves revision three for a late correction.
                if count > 3 || i > 64 * 1024 {
                    return Err(invalid());
                }
                drop(draft.take());
                let (confirm, wait) = oneshot::channel();
                draft = Some(Draft {
                    key: value,
                    started: Instant::now(),
                    confirm,
                    frames: launch(turn, wait),
                });
            }
        }
    }
    if !buf.is_empty() {
        return Err(invalid());
    }
    let (turn, key) = confirmed.ok_or_else(invalid)?;
    Ok((turn, count, draft.and_then(|d| d.commit(&key))))
}

impl VoiceTurn {
    pub(super) fn accepts_memory(&self, owner: Option<Uuid>, headers: &HeaderMap) -> bool {
        self.memory
            .as_ref()
            .is_some_and(|m| m.version == 1 && m.finalized)
            && owner.is_some()
            && self.desktop_session.is_some()
            && self.blueprint.is_none()
            && self.history.is_empty()
            && !headers.contains_key("x-vox-desktop")
            && !headers.contains_key("x-vox-preview")
            && headers.get(header::ACCEPT).and_then(|h| h.to_str().ok())
                == Some("application/x-ndjson")
    }
    fn accepts_preparation(&self, id: Uuid, owner: Option<Uuid>, headers: &HeaderMap) -> bool {
        self.memory.is_none()
            && self.desktop_session == Some(id)
            && self.blueprint.is_none()
            && owner.is_some()
            && headers.get(header::ACCEPT).and_then(|h| h.to_str().ok())
                == Some("application/x-ndjson")
    }
}

// The private stream is opt-in and only available to an authenticated
// Bridge. No HTTP response headers can promote a draft. Only the commit
// frame, emitted after the complete request and gate, enables delivery.
pub(super) fn duplex(
    state: AppState,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let (out, rx) = mpsc::channel::<Value>(16);
    tokio::spawn(async move {
        let read = receive(&state, &headers, request, Some(out.clone()));
        let result = tokio::select! {
            biased;
            _ = out.closed() => return,
            result = read => result,
        };
        let Ok((turn, Some(tenant), ms, Some(session), count, prepared)) = result else {
            return;
        };
        let Some(agent) = state.agent else { return };
        let lead = prepared.as_ref().map(|(lead, _)| *lead);
        let mut frames = match prepared {
            Some((_, rx)) => rx,
            None => start(
                agent,
                state.service,
                tenant,
                turn,
                Some(session),
                None,
                None,
            ),
        };
        if out
            .send(json!({"commit":true,"drafts":count,"lead_ms":lead,"owner_ms":ms}))
            .await
            .is_err()
        {
            return;
        }
        loop {
            let next = tokio::select! {
                biased;
                _ = out.closed() => return,
                item = frames.recv() => item,
            };
            let Some(frame) = next else { return };
            if out.send(frame).await.is_err() {
                return;
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let line = format!("{}\n", rx.recv().await?);
        Some((Ok::<_, std::convert::Infallible>(line), rx))
    });
    (
        [
            ("content-type", "application/x-ndjson"),
            ("x-vox-preview", "1"),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}

pub(super) async fn receive(
    state: &AppState,
    headers: &HeaderMap,
    request: axum::extract::Request,
    preview: Option<mpsc::Sender<Value>>,
) -> Result<(VoiceTurn, Option<Uuid>, u128, Option<Uuid>, usize, Prepared), ApiError> {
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
    if let Some(id) = early
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/x-ndjson")
    {
        return tokio::time::timeout(Duration::from_secs(7), async {
            let (owner, ms) = lookup(id).await?;
            let owner = owner.ok_or(ApiError(StatusCode::FORBIDDEN, "desktop_session_required"))?;
            let agent = state.agent.as_ref().ok_or(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "agent_unavailable",
            ))?;
            let mut revision = 0;
            let (turn, count, draft) =
                framed(request.into_body(), id, owner, headers, |turn, wait| {
                    revision += 1;
                    start(
                        agent.clone(),
                        state.service.clone(),
                        owner,
                        turn,
                        Some(id),
                        Some(wait),
                        preview.clone().map(|out| (revision, out)),
                    )
                })
                .await?;
            Ok((turn, Some(owner), ms, early, count, draft))
        })
        .await
        .map_err(|_| ApiError(StatusCode::REQUEST_TIMEOUT, "voice_turn_timeout"))?;
    }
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
    Ok((turn, owner, lookup_ms, early, 0, None))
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

    fn context() -> (Uuid, Uuid, HeaderMap) {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, "application/x-ndjson".parse().unwrap());
        (Uuid::from_u128(4), Uuid::from_u128(6), headers)
    }

    fn turn(text: &str) -> Value {
        json!({"desktop_session":context().0,"transcript":text,"history":[]})
    }

    #[test]
    fn memory_requires_plain_authenticated_final_and_never_prepares() {
        let (session, owner, mut headers) = context();
        let mut value = turn("What is Atlas?");
        value["memory"] = json!({"version":1,"finalized":true,"turn":7});
        let parse = |value: &Value| serde_json::from_value::<VoiceTurn>(value.clone()).unwrap();
        let valid = parse(&value);
        assert!(valid.accepts_memory(Some(owner), &headers));
        assert!(!valid.accepts_preparation(session, Some(owner), &headers));
        assert!(!valid.accepts_memory(None, &headers));
        for (key, bad) in [("version", json!(2)), ("finalized", json!(false))] {
            let mut input = value.clone();
            input["memory"][key] = bad;
            assert!(!parse(&input).accepts_memory(Some(owner), &headers));
        }
        value["desktop_session"] = Value::Null;
        assert!(!parse(&value).accepts_memory(Some(owner), &headers));
        headers.insert("x-vox-preview", "1".parse().unwrap());
        assert!(!valid.accepts_memory(Some(owner), &headers));
    }

    #[test]
    fn never_reuses_a_changed_request() {
        assert!(matches_final(
            turn("Don’t   add  12"),
            &turn("Don't add 12.")
        ));
        assert!(!matches_final(turn("Add 1 2"), &turn("Add 12")));
        let original = turn("Add 12");
        assert!(matches_final(original.clone(), &turn("Add 12.")));
        for changed in [
            "Add 1.2",
            "Add 12 more",
            "add 12",
            "Don't add 12",
            "Add 12%",
        ] {
            assert!(!matches_final(original.clone(), &turn(changed)));
        }
        assert!(!matches_final(turn("Add 12?"), &turn("Add 12!")));
        for field in ["identity", "workspace_v1", "history", "desktop_session"] {
            let mut changed = turn("Add 12.");
            changed[field] = json!("other");
            assert!(!matches_final(original.clone(), &changed));
        }
    }

    #[tokio::test]
    async fn private_frames_and_dispatch_wait_for_confirmation_and_eof() {
        let (id, owner, headers) = context();
        let (tx, rx) = mpsc::channel::<String>(4);
        let body =
            axum::body::Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
                Some((Ok::<_, std::io::Error>(rx.recv().await?), rx))
            }));
        let (ready, mut observe) = mpsc::channel(2);
        let job = tokio::spawn(async move {
            framed(body, id, owner, &headers, |_, wait| {
                let (send, rx) = mpsc::channel(2);
                send.try_send(json!({"delta":"private"})).unwrap();
                ready.try_send((wait, send)).unwrap();
                rx
            })
            .await
        });
        let d = json!({"draft":turn("Count to ten")}).to_string();
        tx.send(d[..6].to_owned()).await.unwrap();
        tx.send(format!("{}\n", &d[6..])).await.unwrap();
        let (mut first, first_tx) = observe.recv().await.unwrap();
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        tx.send(format!(
            "{}\n{}\n",
            json!({"draft":turn("Count to twenty")}),
            json!({"final":turn("Count to twenty.")})
        ))
        .await
        .unwrap();
        let (mut second, _) = observe.recv().await.unwrap();
        assert!(first.await.is_err());
        assert!(first_tx.is_closed());
        assert!(matches!(
            second.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(!job.is_finished());
        drop(tx);
        let (_, count, Some((_, mut frames))) = job.await.unwrap().ok().unwrap() else {
            panic!()
        };
        assert_eq!(count, 2);
        assert!(second.await.is_ok());
        assert_eq!(frames.recv().await.unwrap()["delta"], "private");
        assert!(frames.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_late_correction_can_only_commit_the_last_revision() {
        let (id, owner, headers) = context();
        for n in [3, 4] {
            let mut data = String::new();
            for rev in 1..=n {
                data.push_str(&format!(
                    "{}\n",
                    json!({"draft":turn(&format!("Count to {rev}"))})
                ));
            }
            data.push_str(&format!("{}\n", json!({"final":turn("Count to 3.")})));
            let mut gates = vec![];
            let result = framed(
                axum::body::Body::from(data),
                id,
                owner,
                &headers,
                |_, wait| {
                    gates.push(wait);
                    let (tx, rx) = mpsc::channel(1);
                    tx.try_send(json!({"delta":"private"})).unwrap();
                    rx
                },
            )
            .await;
            assert_eq!(gates.len(), 3);
            if n == 3 {
                assert!(matches!(result, Ok((_, 3, Some(_)))));
                gates.pop().unwrap().await.unwrap();
            } else {
                assert!(result.is_err());
            }
            for gate in gates {
                assert!(gate.await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn incomplete_changed_or_duplicate_finals_never_unlock_the_draft() {
        let (id, owner, headers) = context();
        let d = format!("{}\n", json!({"draft":turn("Save this task")}));
        let f = format!("{}\n", json!({"final":turn("Save this task")}));
        let change = format!("{}\n", json!({"final":turn("Do not save this task")}));
        for tail in [
            String::new(),
            format!("{f}{f}"),
            format!("{f}truncated"),
            change.clone(),
        ] {
            let mut gate = None;
            let result = framed(
                axum::body::Body::from(format!("{d}{tail}")),
                id,
                owner,
                &headers,
                |_, wait| {
                    gate = Some(wait);
                    let (send, rx) = mpsc::channel(1);
                    send.try_send(json!({"delta":"never released"})).unwrap();
                    rx
                },
            )
            .await;
            assert!(gate.unwrap().await.is_err());
            if tail == change {
                assert!(matches!(result, Ok((_, 1, None))));
            } else {
                assert!(result.is_err());
            }
        }
    }
}
