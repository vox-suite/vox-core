//! Incremental OpenAI-compatible voice completions. Only text is eligible
//! for synthesis. A tool call is assembled and validated by the normal
//! authorization path, never executed from a partial frame.
use super::{AgentError, Completion, MAX_MESSAGE_BYTES};
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;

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
) -> Result<Completion, AgentError> {
    let mut state = Decoder::default();
    let mut total = 0;
    while let Some(chunk) = response.chunk().await.map_err(|_| AgentError::Upstream)? {
        total += chunk.len();
        if total > 1024 * 1024 {
            return Err(AgentError::Upstream);
        }
        state.buffer.extend_from_slice(&chunk);
        while let Some(i) = state.buffer.iter().position(|&c| c == b'\n') {
            let line: Vec<_> = state.buffer.drain(..=i).collect();
            if let Some(text) = state.line(&line)? {
                tx.send(json!({"delta":text}))
                    .await
                    .map_err(|_| AgentError::Upstream)?;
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
