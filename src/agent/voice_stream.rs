//! Incremental OpenAI-compatible voice completions. Only text is eligible
//! for synthesis. A tool call is assembled and validated by the normal
//! authorization path, never executed from a partial frame.
use super::{AgentError, Completion, MAX_MESSAGE_BYTES};
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;
use tokio::time::{Duration, Instant, timeout_at};

type Preview = (usize, Sender<Value>);

pub(super) struct Live<'a> {
    agent: &'a super::Agent,
    messages: &'a [Value],
    preview: Option<Preview>,
}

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
        preview: Option<Preview>,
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
        read(
            response,
            tx,
            emitted,
            VOICE_MODEL,
            Some(deadline),
            Some(Live {
                agent,
                messages,
                preview,
            }),
        )
        .await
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
    preview: Option<Preview>,
) -> Result<Completion, AgentError> {
    let mut emitted = false;
    if let Some(gateway) = &agent.voice {
        let result = gateway
            .complete(agent, messages, tools, tx, &mut emitted, preview)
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

// Send a bounded sentence or substantial spoken clause, never a tool frame.
// A draft preview is private. Commit and the authoritative deltas follow
// independently and are checked again at the synthesizer.
fn opening(text: &str) -> Option<&str> {
    let text = text.trim_start();
    for (i, c) in text.char_indices().take_while(|(i, _)| *i < 640) {
        let (head, tail) = text.split_at(i + c.len_utf8());
        // A separator within a number or a timestamp is not a pause.
        // Require actual whitespace for clauses, even at a delta boundary.
        if matches!(c, ',' | ';' | ':')
            && tail.starts_with(char::is_whitespace)
            && head.split_whitespace().nth(4).is_some()
            && head.len() >= 24
        {
            return Some(head);
        }
        if matches!(c, '.' | '!' | '?')
            && (tail.is_empty() || tail.starts_with(char::is_whitespace))
            && head.chars().count() >= 4
            && !head.ends_with("...")
        {
            return Some(head);
        }
    }
    None
}

// A slow text stream may already be audible. A single bounded, tool-free
// repair can finish it only if every emitted byte is reproduced exactly.
// Unlike retrying a turn this cannot replay a prefix or dispatch an action.
async fn recover_text(
    agent: &super::Agent,
    mut messages: Vec<Value>,
    prefix: String,
) -> Option<String> {
    messages.push(json!({"role":"assistant","content":prefix}));
    messages.push(json!({"role":"user","content":"Finish the spoken answer. Return the full answer starting with the previous assistant text verbatim. No tools."}));
    let result = agent.complete(&messages, &[], 1024, false).await.ok()?;
    let [choice] = result.choices.as_slice() else {
        return None;
    };
    if choice.finish_reason != "stop" || !choice.message.tool_calls.is_empty() {
        return None;
    }
    let full = choice.message.content.as_deref()?;
    verified_tail(&prefix, full).map(str::to_owned)
}

fn verified_tail<'a>(prefix: &str, full: &'a str) -> Option<&'a str> {
    if prefix.trim().is_empty() || full.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    let tail = full.strip_prefix(prefix)?;
    if tail.trim().is_empty() || tail.trim_start().starts_with(prefix.trim()) {
        return None;
    }
    Some(tail)
}

pub(super) async fn read(
    mut response: reqwest::Response,
    tx: &Sender<Value>,
    emitted: &mut bool,
    model: &str,
    startup: Option<Instant>,
    mut live: Option<Live<'_>>,
) -> Result<Completion, AgentError> {
    let mut state = Decoder::default();
    let mut total = 0;
    let mut last_text = Instant::now();
    let mut attempted = false;
    let mut repair = None;
    loop {
        // A pending repair lives across comments, pings and partial SSE
        // frames. Actual text progress cancels it. No detached requests.
        let chunk = if *emitted {
            let limit = last_text + Duration::from_secs(4);
            tokio::select! {
                biased;
                _=tokio::time::sleep_until(limit)=>{
                    eprintln!("voice_timing event=voice_stream_stalled");
                    return Err(AgentError::Upstream)
                },
                _=tokio::time::sleep_until(last_text+Duration::from_millis(900)), if !attempted && live.is_some()=>{
                    if let Some(ctx)=live.as_ref(){
                        attempted=true;
                        eprintln!("voice_timing event=voice_stream_slow");
                        repair=Some(Box::pin(recover_text(ctx.agent,ctx.messages.to_vec(),state.content.clone())));
                    }
                    continue
                },
                result=response.chunk()=>result,
                tail=async {repair.as_mut().unwrap().await}, if repair.is_some()=>{
                    repair=None;
                    if let Some(tail)=tail {
                        eprintln!("voice_timing event=voice_stream_recovered");
                        tx.send(json!({"delta":tail,"recovery_model":live.as_ref().unwrap().agent.model})).await.map_err(|_|AgentError::Upstream)?;
                        state.content.push_str(&tail);
                        state.finish=Some("stop".into());
                        return state.finish();
                    }
                    continue
                }
            }
        } else if let Some(until) = startup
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
                repair = None;
                if !text.trim().is_empty() {
                    last_text = Instant::now();
                }
                if let Some(ctx) = live.as_mut()
                    && ctx.preview.is_some()
                    && let Some(head) = opening(&state.content)
                    && let Some((revision, out)) = ctx.preview.take()
                {
                    let _ = out.try_send(json!({"preview":revision,"speech":head,"opening":true}));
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
    #[test]
    fn opening_and_recovery_are_bounded_and_exact() {
        assert_eq!(opening("The number is 3.14"), None);
        assert_eq!(
            opening("Once the air has cooled, it falls"),
            Some("Once the air has cooled,")
        );
        assert_eq!(opening("Once the air has cooled,"), None);
        assert_eq!(opening("The wheel can spin at 2,000 rpm"), None);
        assert_eq!(opening("The clock will strike at 12:30"), None);
        assert_eq!(opening("First, listen"), None);
        assert_eq!(
            opening("First sentence. Another one."),
            Some("First sentence.")
        );
        assert_eq!(opening(&"x".repeat(700)), None);
        assert_eq!(verified_tail("First.", "First. Second."), Some(" Second."));
        for invalid in [
            "First.",
            "First! Second.",
            "First. First. Second.",
            " First. Second.",
        ] {
            assert_eq!(verified_tail("First.", invalid), None);
        }
    }

    #[tokio::test]
    async fn stalled_speech_only_appends_a_verified_suffix() {
        use axum::body::Body;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for aligned in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let primary = post(move || async move {
                let stream = futures_util::stream::unfold(0, move |i| async move {
                    let data = match i {
                        0 => format!(
                            "data: {}\n",
                            json!({"choices":[{"delta":{"content":"First sentence."}}]})
                        ),
                        1 => {
                            tokio::time::sleep(Duration::from_millis(950)).await;
                            ": keepalive\n".to_owned()
                        }
                        2 => {
                            tokio::time::sleep(Duration::from_millis(if aligned {
                                8600
                            } else {
                                400
                            }))
                            .await;
                            format!(
                                "data: {}\n",
                                json!({"choices":[{"delta":{"content":" Original."},"finish_reason":"stop"}]})
                            )
                        }
                        _ => return None,
                    };
                    Some((Ok::<_, std::convert::Infallible>(data), i + 1))
                });
                (
                    [("content-type", "text/event-stream")],
                    Body::from_stream(stream),
                )
            });
            let secondary = post(move |Json(request): Json<Value>| {
                count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert!(request.get("tools").is_none());
                    assert_eq!(request["messages"][0]["content"], "First sentence.");
                    tokio::time::sleep(Duration::from_millis(110)).await;
                    let text = if aligned {
                        "First sentence. Verified."
                    } else {
                        "Different text."
                    };
                    Json(json!({"choices":[{"finish_reason":"stop","message":{"content":text}}]}))
                }
            });
            let app = Router::new()
                .route("/voice", primary)
                .route("/general", secondary);
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut agent =
                super::super::Agent::new("normal".into(), "test".into(), format!("{url}/general"))
                    .unwrap();
            agent.voice = Some(Gateway {
                url: format!("{url}/voice"),
                key: "test".into(),
                unavailable_until: Default::default(),
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let (preview, mut early) = tokio::sync::mpsc::channel(1);
            let begin = Instant::now();
            let task =
                tokio::spawn(async move { plan(&agent, &[], &[], &tx, Some((2, preview))).await });
            let head = tokio::time::timeout(Duration::from_millis(800), early.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(head["preview"], 2);
            assert_eq!(head["speech"], "First sentence.");
            assert!(!task.is_finished());
            let done = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let tail = if aligned { " Verified." } else { " Original." };
            assert_eq!(rx.recv().await.unwrap()["delta"], "First sentence.");
            assert_eq!(rx.recv().await.unwrap()["delta"], tail);
            assert!(rx.recv().await.is_none());
            assert_eq!(
                done.choices[0].message.content.as_ref().unwrap(),
                &format!("First sentence.{tail}")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            eprintln!(
                "stall check aligned={aligned} finished_ms={}",
                begin.elapsed().as_millis()
            );
            server.abort();
        }
    }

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
                None,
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
                None,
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
