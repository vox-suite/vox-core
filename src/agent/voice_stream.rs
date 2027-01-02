//! Incremental OpenAI-compatible voice completions. Only text is eligible
//! for synthesis. A tool call is assembled and validated by the normal
//! authorization path, never executed from a partial frame.
use super::{AgentError, Completion, MAX_MESSAGE_BYTES};
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;
use tokio::time::{Duration, Instant, timeout_at};

const VOICE_MODEL: &str = "gemma-4-31b";
const VOICE_URL: &str = "https://llm-gateway.assemblyai.com/v1/chat/completions";

pub(super) struct Gateway {
    url: String,
    key: String,
    unavailable_until: std::sync::Mutex<Option<Instant>>,
}

impl Gateway {
    pub(super) fn configured() -> Result<Option<Self>, &'static str> {
        match std::env::var("VOX_VOICE_MODEL").as_deref() {
            Ok(VOICE_MODEL) => {
                let key = std::env::var("ASSEMBLY_AI_API_KEY")
                    .ok()
                    .filter(|k| !k.trim().is_empty())
                    .ok_or("Missing AssemblyAI key for voice inference")?;
                Ok(Some(Self {
                    url: VOICE_URL.into(),
                    key,
                    unavailable_until: Default::default(),
                }))
            }
            Ok("default" | "") | Err(_) => Ok(None),
            _ => Err("Unsupported VOX_VOICE_MODEL"),
        }
    }

    async fn complete(
        &self,
        agent: &super::Agent,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Value>,
        emitted: &mut bool,
    ) -> Result<Completion, AgentError> {
        let rule = super::Rule::service("orchestrator", "model").ok_or(AgentError::Denied)?;
        super::authorize_dispatch(&rule)?;
        // Do not add a rejected provider round trip to every spoken draft.
        if self
            .unavailable_until
            .lock()
            .unwrap()
            .is_some_and(|t| Instant::now() < t)
        {
            return Err(AgentError::Upstream);
        }
        let mut request = json!({"model":VOICE_MODEL,"messages":messages,"stream":true,"max_tokens":1024,"service_tier":"fast","reasoning_effort":"none"});
        if !tools.is_empty() {
            request["tools"] = json!(tools);
        }
        // Bound time to first content, never time out an audible stream to
        // race a second model. The shared HTTP client bounds the entire turn.
        let deadline = Instant::now() + Duration::from_millis(1100);
        let response = timeout_at(
            deadline,
            agent
                .client
                .post(&self.url)
                .header(reqwest::header::AUTHORIZATION, &self.key)
                .json(&request)
                .send(),
        )
        .await
        .map_err(|_| AgentError::Upstream)?
        .map_err(|_| AgentError::Upstream)?;
        if !response.status().is_success() {
            if matches!(response.status().as_u16(), 400..=404 | 429) {
                *self.unavailable_until.lock().unwrap() =
                    Some(Instant::now() + Duration::from_secs(60));
            }
            eprintln!(
                "voice_timing event=voice_gateway_rejected status={}",
                response.status().as_u16()
            );
            return Err(AgentError::Upstream);
        }
        if !response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"))
        {
            return Err(AgentError::Upstream);
        }
        read(response, tx, emitted, VOICE_MODEL, Some(deadline)).await
    }
}

// A tool-only completion may never send a delta. Stop waiting as soon as
// Bridge abandons the turn, before any operation can be dispatched.
pub(super) async fn while_connected<T>(
    tx: &Sender<Value>,
    completion: impl std::future::Future<Output = Result<T, AgentError>>,
) -> Result<T, AgentError> {
    tokio::select! {
        biased;
        _ = tx.closed() => Err(AgentError::Upstream),
        result = completion => result,
    }
}

// Recover a malformed tool stream with a single structured completion, while
// still inside while_connected and before dispatching any tool. Never replay
// text once the caller could have heard any of it.
pub(super) async fn plan(
    agent: &super::Agent,
    messages: &[Value],
    tools: &[Value],
    tx: &Sender<Value>,
) -> Result<Completion, AgentError> {
    let mut emitted = false;
    if let Some(gateway) = &agent.voice {
        let result = gateway
            .complete(agent, messages, tools, tx, &mut emitted)
            .await;
        if emitted || tx.is_closed() || !needs_recovery(&result) {
            return result;
        }
        eprintln!("voice_timing event=voice_model_fallback");
    }
    let result = agent
        .completion(messages, tools, 1024, false, Some((tx, &mut emitted)))
        .await;
    if emitted || tools.is_empty() || tx.is_closed() {
        return result;
    }
    if !needs_recovery(&result) {
        return result;
    }
    eprintln!("voice_timing event=retry_unspoken_completion");
    agent.complete(messages, tools, 1024, false).await
}

fn needs_recovery(result: &Result<Completion, AgentError>) -> bool {
    match result {
        Err(AgentError::Upstream) => true,
        Ok(c) => match c.choices.as_slice() {
            [choice] if choice.finish_reason == "tool_calls" => {
                match choice.message.tool_calls.as_slice() {
                    [call] => {
                        call.id.is_empty()
                            || call.kind != "function"
                            || call.function.name.is_empty()
                            || serde_json::from_str::<Value>(&call.function.arguments).is_err()
                    }
                    _ => true,
                }
            }
            [choice] => {
                choice.finish_reason == "stop"
                    && (choice
                        .message
                        .content
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                        || !choice.message.tool_calls.is_empty())
            }
            _ => true,
        },
        _ => false,
    }
}

#[derive(Default)]
struct Decoder {
    buffer: Vec<u8>,
    content: String,
    call: Option<Value>,
    finish: Option<String>,
}

impl Decoder {
    fn line(&mut self, raw: &[u8]) -> Result<Option<String>, AgentError> {
        let line = std::str::from_utf8(raw).map_err(|_| AgentError::Upstream)?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            return Ok(None);
        };
        if data == "[DONE]" || data.is_empty() {
            return Ok(None);
        }
        let frame: Value = serde_json::from_str(data).map_err(|_| AgentError::Upstream)?;
        let choices = frame["choices"].as_array().ok_or(AgentError::Upstream)?;
        if choices.is_empty() {
            return Ok(None);
        }
        let [choice] = choices.as_slice() else {
            return Err(AgentError::Upstream);
        };
        if self.finish.is_some() || choice["index"].as_u64().unwrap_or(0) != 0 {
            return Err(AgentError::Upstream);
        }
        let delta = &choice["delta"];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.to_owned());
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for piece in calls {
                if piece["index"].as_u64().unwrap_or(0) != 0 || !self.content.trim().is_empty() {
                    return Err(AgentError::Upstream);
                }
                let call = self.call.get_or_insert_with(
                    || json!({"id":"","type":"function","function":{"name":"","arguments":""}}),
                );
                for field in ["id", "type", "extra_content"] {
                    if !piece[field].is_null() {
                        call[field] = piece[field].clone();
                    }
                }
                for field in ["name", "arguments"] {
                    if let Some(value) = piece["function"][field].as_str() {
                        let dest = &mut call["function"][field];
                        *dest = json!(format!("{}{value}", dest.as_str().unwrap_or_default()));
                    }
                }
            }
        }
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            if self.call.is_some() || self.content.len() + text.len() > MAX_MESSAGE_BYTES {
                return Err(AgentError::Upstream);
            }
            self.content.push_str(text);
            return Ok(Some(text.to_owned()));
        }
        Ok(None)
    }
    fn finish(self) -> Result<Completion, AgentError> {
        let reason = self.finish.ok_or(AgentError::Upstream)?;
        let calls: Vec<_> = self.call.into_iter().collect();
        if !matches!(
            (reason.as_str(), calls.len()),
            ("stop", 0) | ("tool_calls", 1)
        ) {
            return Err(AgentError::Upstream);
        }
        serde_json::from_value(json!({"choices":[{"finish_reason":reason,"message":{"content":self.content,"tool_calls":calls}}]})).map_err(|_|AgentError::Upstream)
    }
}

pub(super) async fn read(
    mut response: reqwest::Response,
    tx: &Sender<Value>,
    emitted: &mut bool,
    model: &str,
    startup: Option<Instant>,
) -> Result<Completion, AgentError> {
    let mut state = Decoder::default();
    let mut total = 0;
    loop {
        let chunk = if let Some(until) = startup
            && !*emitted
            && state.call.is_none()
        {
            timeout_at(until, response.chunk())
                .await
                .map_err(|_| AgentError::Upstream)?
        } else {
            response.chunk().await
        };
        let Some(chunk) = chunk.map_err(|_| AgentError::Upstream)? else {
            break;
        };
        total += chunk.len();
        if total > 1024 * 1024 {
            return Err(AgentError::Upstream);
        }
        state.buffer.extend_from_slice(&chunk);
        while let Some(i) = state.buffer.iter().position(|&c| c == b'\n') {
            let line: Vec<_> = state.buffer.drain(..=i).collect();
            if let Some(text) = state.line(&line)? {
                if !*emitted && text.trim().is_empty() && state.finish.is_none() {
                    continue;
                }
                let mut frame = json!({"delta":text});
                if !*emitted {
                    frame["voice_model"] = json!(model);
                }
                *emitted = true;
                tx.send(frame).await.map_err(|_| AgentError::Upstream)?;
            }
            if state.finish.is_some() {
                return state.finish();
            }
        }
        if state.buffer.len() > 32768 {
            return Err(AgentError::Upstream);
        }
    }
    state.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn disconnected_tool_turn_releases_permit_without_dispatch() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let slots = tokio::sync::Semaphore::new(1);
        let permit = slots.try_acquire().unwrap();
        let (answer, delayed) = tokio::sync::oneshot::channel::<()>();
        let mut operation = Box::pin(async {
            let _permit = permit;
            while_connected(&tx, async {
                delayed.await.unwrap();
                Ok(())
            })
            .await
        });
        assert!(futures_util::poll!(&mut operation).is_pending());
        drop(rx);
        answer.send(()).unwrap();
        assert!(operation.await.is_err());
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn deltas_are_verbatim_and_must_finish() {
        let mut state = Decoder::default();
        for token in ["Hello", ", ", "世界."] {
            let data = json!({"choices":[{"delta":{"content":token}}]});
            assert_eq!(
                state
                    .line(format!("data: {data}\r\n").as_bytes())
                    .unwrap()
                    .as_deref(),
                Some(token)
            );
        }
        state
            .line(br#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#)
            .unwrap();
        assert_eq!(
            state.finish().unwrap().choices[0]
                .message
                .content
                .as_deref(),
            Some("Hello, 世界.")
        );
        assert!(Decoder::default().finish().is_err());
    }
    #[test]
    fn tool_fragments_never_become_voice() {
        let mut state = Decoder::default();
        for part in [
            json!({"index":0,"id":"x","type":"function","function":{"name":"tasks","arguments":"{"}}),
            json!({"index":0,"function":{"arguments":"}"}}),
        ] {
            let data = json!({"choices":[{"delta":{"tool_calls":[part]}}]});
            assert_eq!(
                state.line(format!("data: {data}").as_bytes()).unwrap(),
                None
            );
        }
        state
            .line(br#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#)
            .unwrap();
        assert_eq!(
            state.finish().unwrap().choices[0].message.tool_calls[0]
                .function
                .arguments,
            "{}"
        );
    }
}

#[cfg(test)]
mod recovery {
    use super::*;
    use axum::{Json, Router, routing::post};
    #[tokio::test]
    async fn voice_route_only_falls_back_before_first_spoken_delta() {
        use axum::http::{HeaderMap, StatusCode};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for mode in ["success", "rejected", "truncated"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let count = Arc::new(AtomicUsize::new(0));
            let calls = count.clone();
            let stream = [("content-type", "text/event-stream")];
            let voice = move |headers: HeaderMap, Json(req): Json<Value>| async move {
                assert_eq!(headers["authorization"], "voice-key");
                assert_eq!(req["model"], VOICE_MODEL);
                assert_eq!(req["service_tier"], "fast");
                assert_eq!(req["reasoning_effort"], "none");
                assert_eq!(req["max_tokens"], 1024);
                assert_eq!(req["stream"], true);
                assert_eq!(req["tools"][0]["function"]["name"], "show_workspace");
                let status = if mode == "rejected" {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::OK
                };
                let finish = (mode != "truncated").then_some("stop");
                let frame =
                    json!({"choices":[{"delta":{"content":"Voice"},"finish_reason":finish}]});
                (status, stream, format!("data: {frame}\n"))
            };
            let app=Router::new().route("/voice",post(voice)).route("/general",post(move || {
                calls.fetch_add(1,Ordering::SeqCst);
                async move {
                    let frame=json!({"choices":[{"delta":{"content":"General"},"finish_reason":"stop"}]});
                    (stream,format!("data: {frame}\n"))
                }
            }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut agent = super::super::Agent::new(
                "normal".into(),
                "general-key".into(),
                format!("{url}/general"),
            )
            .unwrap();
            agent.voice = Some(Gateway {
                key: "voice-key".into(),
                unavailable_until: Default::default(),
                url: format!("{url}/voice"),
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel(3);
            let result = plan(
                &agent,
                &[],
                &[super::super::workspace::schema(None, true)],
                &tx,
            )
            .await;
            assert_eq!(result.is_err(), mode == "truncated");
            let fallback = mode == "rejected";
            assert_eq!(
                agent
                    .voice
                    .as_ref()
                    .unwrap()
                    .unavailable_until
                    .lock()
                    .unwrap()
                    .is_some(),
                fallback
            );
            assert_eq!(count.load(Ordering::SeqCst), usize::from(fallback));
            let frame = rx.try_recv().unwrap();
            assert_eq!(
                frame["voice_model"],
                if fallback { "normal" } else { VOICE_MODEL }
            );
            assert_eq!(frame["delta"], if fallback { "General" } else { "Voice" });
            assert!(rx.try_recv().is_err());
            server.abort();
        }
    }

    #[tokio::test]
    async fn retries_unspoken_plans_only_and_never_dispatches() {
        for spoken in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let app=Router::new().route("/",post(move |Json(req):Json<Value>| async move {
                if req["stream"]==true {
                    let delta=if spoken {json!({"content":"Hello"})}else{json!({"tool_calls":[{"index":0}]})};
                    ([( "content-type","text/event-stream")],format!("data: {}\n",json!({"choices":[{"delta":delta}]})))
                }else{
                    let call=json!({"id":"call","type":"function","function":{"name":"show_workspace","arguments":"{}"}});
                    ([("content-type","application/json")],json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[call]}}]}).to_string())
                }
            }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let agent =
                super::super::Agent::new("test-model".into(), "test-key".into(), url).unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            let result = plan(
                &agent,
                &[],
                &[super::super::workspace::schema(None, true)],
                &tx,
            )
            .await;
            if spoken {
                assert!(result.is_err());
                assert_eq!(rx.try_recv().unwrap()["delta"], "Hello");
            } else {
                assert_eq!(
                    result.unwrap().choices[0].message.tool_calls[0]
                        .function
                        .name,
                    "show_workspace"
                );
                assert!(rx.try_recv().is_err());
            }
            server.abort();
        }
    }
}
