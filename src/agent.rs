use std::{env, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::Semaphore, time::timeout};

use crate::policy::{Operation, Rule};

const OPENAI_CHAT_URL: &str = "https://api.openai.com/v1/chat/completions";
const TIME_TOOL: &str = "get_utc_time";

struct ToolRegistration {
    name: &'static str,
    description: &'static str,
    run: fn(Value) -> Result<Value, AgentError>,
}

const TOOLS: &[ToolRegistration] = &[ToolRegistration {
    name: TIME_TOOL,
    description: "Read the current time in UTC from Vox Core.",
    run: |args| {
        if !args.as_object().is_some_and(|fields| fields.is_empty()) {
            return Err(AgentError::Upstream);
        }
        Ok(json!({"utc": chrono::Utc::now().to_rfc3339()}))
    },
}];
const MAX_MESSAGE_BYTES: usize = 4_096;
const MAX_RESPONSE_BYTES: usize = 32_768;
const MAX_TOOL_ROUNDS: usize = 2;
const TURN_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Agent {
    client: reqwest::Client,
    model: String,
    api_key: String,
    url: String,
    turns: Semaphore,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("Orchestrator invocation is denied")]
    Denied,
    #[error("Message must contain 1 to 4096 UTF-8 bytes")]
    InvalidMessage,
    #[error("The configured model is unavailable or returned an invalid response")]
    Upstream,
    #[error("The model exceeded the tool call limit")]
    ToolLimit,
    #[error("All agent turns are in use")]
    Busy,
}

impl Agent {
    pub fn from_env() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let model = match env::var("VOX_AGENT_MODEL") {
            Ok(model) if !model.trim().is_empty() => model,
            Ok(_) | Err(env::VarError::NotPresent) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let api_key = env::var("OPENAI_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())
            .ok_or("OPENAI_API_KEY is required when VOX_AGENT_MODEL is set")?;
        Ok(Some(Self::new(model, api_key, OPENAI_CHAT_URL.into())?))
    }

    fn new(model: String, api_key: String, url: String) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(TURN_TIMEOUT)
                .build()?,
            model,
            api_key,
            url,
            turns: Semaphore::new(8),
        })
    }

    pub async fn chat(&self, message: &str, rule: &Rule) -> Result<String, AgentError> {
        authorize_dispatch(rule)?;
        let message = message.trim();
        if message.is_empty() || message.len() > MAX_MESSAGE_BYTES {
            return Err(AgentError::InvalidMessage);
        }
        let _permit = self.turns.try_acquire().map_err(|_| AgentError::Busy)?;
        timeout(TURN_TIMEOUT, self.run_tool_loop(message, rule))
            .await
            .map_err(|_| AgentError::Upstream)?
    }

    async fn run_tool_loop(&self, message: &str, rule: &Rule) -> Result<String, AgentError> {
        let mut messages = vec![json!({"role": "user", "content": message})];
        for round in 0..=MAX_TOOL_ROUNDS {
            let response = self.complete(&messages).await?;
            let [choice] = response.choices.as_slice() else {
                return Err(AgentError::Upstream);
            };
            let assistant = &choice.message;
            if choice.finish_reason == "stop" && assistant.tool_calls.is_empty() {
                return assistant
                    .content
                    .as_ref()
                    .filter(|content| !content.trim().is_empty())
                    .cloned()
                    .ok_or(AgentError::Upstream);
            }
            let [call] = assistant.tool_calls.as_slice() else {
                return Err(AgentError::Upstream);
            };
            if choice.finish_reason != "tool_calls" {
                return Err(AgentError::Upstream);
            }
            if round == MAX_TOOL_ROUNDS {
                return Err(AgentError::ToolLimit);
            }
            let output = dispatch_tool(rule, call)?;
            messages.push(json!({
                "role": "assistant", "content": assistant.content, "tool_calls": [call],
            }));
            messages.push(json!({
                "role": "tool", "tool_call_id": call.id, "content": output,
            }));
        }
        Err(AgentError::ToolLimit)
    }

    async fn complete(&self, messages: &[Value]) -> Result<Completion, AgentError> {
        let model_rule = Rule::service("orchestrator", "model").ok_or(AgentError::Denied)?;
        authorize_dispatch(&model_rule)?;
        let tools: Vec<Value> = TOOLS.iter().map(|tool| json!({
            "type": "function",
            "function": {
                "name": tool.name, "description": tool.description, "strict": true,
                "parameters": { "type": "object", "properties": {}, "required": [], "additionalProperties": false }
            }
        })).collect();
        let mut response = self
            .client
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .json(&json!({
                "model": self.model,
                "messages": messages,
                "store": false,
                "max_completion_tokens": 1024,
                "parallel_tool_calls": false,
                "tools": tools,
            }))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| AgentError::Upstream)?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| AgentError::Upstream)? {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(AgentError::Upstream);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| AgentError::Upstream)
    }
}

fn authorize_dispatch(rule: &Rule) -> Result<(), AgentError> {
    if rule.allows(Operation::Invoke) {
        Ok(())
    } else {
        Err(AgentError::Denied)
    }
}

fn dispatch_tool(rule: &Rule, call: &ToolCall) -> Result<String, AgentError> {
    authorize_dispatch(rule)?;
    if call.kind != "function" || call.id.is_empty() {
        return Err(AgentError::Upstream);
    }
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == call.function.name)
        .ok_or(AgentError::Upstream)?;
    let arguments =
        serde_json::from_str(&call.function.arguments).map_err(|_| AgentError::Upstream)?;
    Ok((tool.run)(arguments)?.to_string())
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    finish_reason: String,
    message: ModelMessage,
}

#[derive(Deserialize)]
struct ModelMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Deserialize, Serialize)]
struct ToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: Function,
}

#[derive(Deserialize, Serialize)]
struct Function {
    name: String,
    arguments: String,
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
    use serde_json::{Value, json};

    use super::*;
    use crate::Grant;

    #[derive(Default)]
    struct Model {
        replies: VecDeque<Value>,
        requests: Vec<Value>,
    }

    async fn mock_model(
        replies: impl IntoIterator<Item = Value>,
    ) -> (Agent, Arc<Mutex<Model>>, tokio::task::JoinHandle<()>) {
        let model = Arc::new(Mutex::new(Model {
            replies: replies.into_iter().collect(),
            ..Default::default()
        }));
        let app = Router::new()
            .route("/", post(|State(model): State<Arc<Mutex<Model>>>, Json(request): Json<Value>| async move {
                let mut model = model.lock().unwrap();
                model.requests.push(request);
                model.replies.pop_front().map(Json).ok_or(StatusCode::INTERNAL_SERVER_ERROR)
            }))
            .with_state(model.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let agent = Agent::new("test-model".into(), "test-key".into(), url).unwrap();
        (agent, model, server)
    }

    fn tool_request(name: &str, args: &str) -> Value {
        json!({ "choices": [{
            "finish_reason": "tool_calls",
            "message": { "role": "assistant", "content": null, "tool_calls": [{
                "id": "call_test", "type": "function", "function": { "name": name, "arguments": args }
            }] }
        }] })
    }

    #[tokio::test]
    async fn dispatches_a_model_tool_call_and_returns_the_followup_reply() {
        let (agent, model, server) = mock_model([
            tool_request("get_utc_time", "{}"),
            json!({ "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "Time checked." } }] }),
        ]).await;

        let reply = agent
            .chat("What time is it?", &Rule::agent_dispatch())
            .await
            .unwrap();

        assert_eq!(reply, "Time checked.");
        let model = model.lock().unwrap();
        assert_eq!(model.requests.len(), 2);
        assert_eq!(model.requests[0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            model.requests[0]["tools"][0]["function"]["name"],
            "get_utc_time"
        );
        let messages = model.requests[1]["messages"].as_array().unwrap();
        let tool_message = messages.last().unwrap();
        assert_eq!(tool_message["role"], "tool");
        assert_eq!(tool_message["tool_call_id"], "call_test");
        let result: Value =
            serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(result["utc"].as_str().unwrap()).is_ok());
        server.abort();
    }

    #[tokio::test]
    async fn denies_other_rules_before_contacting_the_model() {
        let (agent, model, server) = mock_model([]).await;
        let rule = Grant::read_write("playback").rule();
        assert!(matches!(
            agent.chat("What time is it?", &rule).await,
            Err(AgentError::Denied)
        ));
        assert!(model.lock().unwrap().requests.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn denies_unregistered_tools_and_invalid_arguments() {
        for (name, args) in [
            ("list_spotify_playback", "{}"),
            ("get_utc_time", r#"{"table":"spotify"}"#),
        ] {
            let (agent, model, server) = mock_model([tool_request(name, args)]).await;
            assert!(matches!(
                agent.chat("Run a tool", &Rule::agent_dispatch()).await,
                Err(AgentError::Upstream)
            ));
            assert_eq!(model.lock().unwrap().requests.len(), 1);
            server.abort();
        }
    }

    #[tokio::test]
    async fn caps_tool_rounds() {
        let (agent, model, server) = mock_model(
            std::iter::repeat_with(|| tool_request("get_utc_time", "{}")).take(MAX_TOOL_ROUNDS + 2),
        )
        .await;

        assert!(matches!(
            agent.chat("Run a tool", &Rule::agent_dispatch()).await,
            Err(AgentError::ToolLimit)
        ));
        assert_eq!(model.lock().unwrap().requests.len(), MAX_TOOL_ROUNDS + 1);
        server.abort();
    }
}
