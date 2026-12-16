use super::{ApiError, AppState, Tenant};
use axum::{Extension, Json, extract::State};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;
use vox_core::home::{self, Fact, Measure};

const INTERVAL: Duration = Duration::from_secs(3 * 3600);
const URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.1-flash-lite:generateContent";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    timezone: String,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Layout {
    Row,
    Lead,
    Stack,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Component {
    Stat,
    Bars,
    Agenda,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Block {
    fact: usize,
    component: Component,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Plan {
    layout: Layout,
    items: Vec<Block>,
}
impl Plan {
    fn validate(self, facts: &[Fact]) -> Option<Self> {
        let mut seen = HashSet::new();
        if !(1..=3).contains(&self.items.len()) {
            return None;
        }
        for item in &self.items {
            let fact = facts.get(item.fact)?;
            if !seen.insert(item.fact)
                || !match item.component {
                    Component::Stat => fact.at.is_none(),
                    Component::Bars => fact.bins.is_some(),
                    Component::Agenda => fact.at.is_some(),
                }
            {
                return None;
            }
        }
        Some(self)
    }
    fn fallback(facts: &[Fact]) -> Self {
        let mut order: Vec<_> = (0..facts.len()).collect();
        order.sort_by_key(|&i| {
            let f = &facts[i];
            (
                match f.measure {
                    Measure::Overdue => 0,
                    Measure::Next => 1,
                    Measure::Minutes => 2,
                    _ => 3,
                },
                f.at,
            )
        });
        let mut seen = HashSet::new();
        let items = order
            .into_iter()
            .filter(|&i| seen.insert(facts[i].source))
            .take(3)
            .map(|fact| {
                let f = &facts[fact];
                Block {
                    fact,
                    component: if f.at.is_some() {
                        Component::Agenda
                    } else if f.bins.is_some() {
                        Component::Bars
                    } else {
                        Component::Stat
                    },
                }
            })
            .collect();
        Self {
            layout: Layout::Row,
            items,
        }
    }
}

struct Cached {
    signature: Value,
    attempted: Instant,
    plan: Option<Plan>,
}
type Entry = Arc<Mutex<Option<Cached>>>;
pub(super) struct Planner {
    entries: Mutex<HashMap<Uuid, Entry>>,
    endpoint: String,
    client: reqwest::Client,
    key: Option<String>,
    slots: Semaphore,
}
impl Planner {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::default(),
            endpoint: URL.into(),
            client: reqwest::Client::new(),
            slots: Semaphore::new(4),
            key: ["GEMINI_API_KEY", "VOX_MEETINGS_GEMINI_API_KEY"]
                .into_iter()
                .filter_map(|name| std::env::var(name).ok())
                .find(|s| !s.trim().is_empty()),
        })
    }
    async fn generate(&self, signature: &Value, facts: &[Fact]) -> Option<Plan> {
        let _slot = self.slots.try_acquire().ok()?;
        let prompt = format!(
            "Design a personal Home strip. Choose 1-3 distinct facts in importance order. No required sources. \
             Prefer imminent plans, meaningful patterns and actionable exceptions. Skip noise. \
             Use row for peers, lead to emphasize first or stack for an agenda. \
             Use agenda only and always for next, bars only for events, stat for other counts or events. \
             Zero-based rows [source,measure,value,today's six four-hour counts,next UTC minute]. \
             Minutes and events are today so far, upcoming and due are next 24h. Now UTC minute {}. Rows: {}",
            Utc::now().timestamp() / 60,
            signature
        );
        let schema = json!({
            "type":"object", "required":["layout","items"],
            "properties":{
                "layout":{"type":"string","enum":["row","lead","stack"]},
                "items":{"type":"array","minItems":1,"maxItems":3,"items":{
                    "type":"object","required":["fact","component"],
                    "properties":{
                        "fact":{"type":"integer","minimum":0,"maximum":facts.len()-1},
                        "component":{"type":"string","enum":["stat","bars","agenda"]}
                    }
                }}
            }
        });
        let response: Value = self
            .client
            .post(&self.endpoint)
            .timeout(Duration::from_secs(5))
            .header("x-goog-api-key", self.key.as_ref()?)
            .json(&json!({
                "contents":[{"parts":[{"text":prompt}]}],
                "generationConfig":{
                    "temperature":0, "maxOutputTokens":180,
                    "thinkingConfig":{"thinkingLevel":"minimal"},
                    "responseMimeType":"application/json","responseJsonSchema":schema
                }
            }))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let text = response
            .pointer("/candidates/0/content/parts/0/text")?
            .as_str()?;
        serde_json::from_str::<Plan>(text).ok()?.validate(facts)
    }
    async fn select(&self, tenant: Uuid, facts: &[Fact]) -> Option<Plan> {
        if facts.is_empty() || self.key.is_none() {
            return None;
        }
        let entry = {
            let mut entries = self.entries.lock().await;
            if entries.len() >= 2048 {
                entries.retain(|_, e| {
                    Arc::strong_count(e) > 1
                        || e.try_lock().is_ok_and(|g| {
                            g.as_ref().is_some_and(|v| v.attempted.elapsed() < INTERVAL)
                        })
                });
                if entries.len() >= 2048 && !entries.contains_key(&tenant) {
                    return None;
                }
            }
            entries.entry(tenant).or_default().clone()
        };
        let mut cache = entry.lock().await;
        let signature = Value::Array(facts.iter().map(Fact::projection).collect());
        if let Some(previous) = cache.as_ref() {
            if previous.signature == signature && previous.plan.is_some() {
                return previous.plan.clone();
            }
            if previous.attempted.elapsed() < INTERVAL {
                // Rebind the agent's choices to current data. Never return a cached
                // value, or use a positional index after a source disappears.
                let mut plan = previous.plan.clone()?;
                for item in &mut plan.items {
                    let selected = &previous.signature[item.fact];
                    item.fact = facts.iter().position(|fact| {
                        selected[0] == fact.source && selected[1] == json!(fact.measure)
                    })?;
                }
                return plan.validate(facts);
            }
        }
        // Reserve the attempt even if the client disconnects while the model runs.
        let state = cache.insert(Cached {
            attempted: Instant::now(),
            signature,
            plan: None,
        });
        state.plan = self.generate(&state.signature, facts).await;
        state.plan.clone()
    }
}
pub(super) async fn render(
    State(state): State<AppState>,
    Extension(planner): Extension<Arc<Planner>>,
    Tenant(tenant): Tenant,
    Json(window): Json<Window>,
) -> Result<Json<Value>, ApiError> {
    let now = Utc::now();
    let facts = home::read(&state.service, tenant, now, &window.timezone).await?;
    let selection = planner.select(tenant, &facts).await;
    let selected_by = if selection.is_some() {
        "agent"
    } else {
        "fallback"
    };
    let plan = selection.unwrap_or_else(|| Plan::fallback(&facts));
    let items: Vec<_> = plan
        .items
        .iter()
        .map(|item| json!({"component":item.component,"data":facts[item.fact]}))
        .collect();
    Ok(Json(
        json!({"version":1,"as_of":now,"selected_by":selected_by,"layout":plan.layout,"items":items}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample() -> Vec<Fact> {
        vec![
            Fact {
                source: "google_calendar",
                measure: Measure::Next,
                value: 1,
                bins: None,
                at: Some(Utc::now()),
                title: Some("Private planning session".into()),
            },
            Fact {
                source: "spotify",
                measure: Measure::Events,
                value: 5,
                bins: Some([1, 2, 2, 0, 0, 0]),
                at: None,
                title: None,
            },
        ]
    }

    #[test]
    fn rejects_invented_data_components_and_repeated_or_invalid_references() {
        let facts = sample();
        for items in [
            json!([]),
            json!([{"component":"bars","fact":0}]),
            json!([{"component":"stat","fact":42}]),
            json!([{"component":"agenda","fact":0,"title":"Invented"}]),
            json!([{"component":"html","fact":0}]),
            json!([{"component":"bars","fact":1},{"component":"stat","fact":1}]),
        ] {
            assert!(
                serde_json::from_value::<Plan>(json!({"layout":"row","items":items}))
                    .ok()
                    .and_then(|p| p.validate(&facts))
                    .is_none()
            );
        }
        assert!(Plan::fallback(&facts).validate(&facts).is_some());
    }

    #[tokio::test]
    async fn coalesces_calls_scopes_cache_and_sends_only_facts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut planner = Planner::new();
        let config = Arc::get_mut(&mut planner).unwrap();
        config.endpoint = format!("http://{}/compose", listener.local_addr().unwrap());
        config.key = Some("fixture".into());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app=Router::new().route("/compose",post(move|Json(body):Json<Value>|{
            counter.fetch_add(1,Ordering::SeqCst);
            async move {
                assert!(!body.to_string().contains("Private planning session"));
                assert_eq!(body["generationConfig"]["maxOutputTokens"],180);
                let plan=json!({"layout":"lead","items":[{"component":"bars","fact":1},{"component":"agenda","fact":0}]});
                Json(json!({"candidates":[{"content":{"parts":[{"text":plan.to_string()}]}}]}))
            }
        }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let user = Uuid::new_v4();
        let facts = sample();
        assert!(planner.select(user, &[]).await.is_none());
        let (a, b) = tokio::join!(planner.select(user, &facts), planner.select(user, &facts));
        assert_eq!(a.unwrap().items[0].fact, 1);
        assert!(b.is_some());
        assert!(planner.select(user, &facts[1..]).await.is_none());
        let mut reordered = sample();
        reordered.reverse();
        assert_eq!(
            planner.select(user, &reordered).await.unwrap().items[0].fact,
            0
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(planner.select(Uuid::new_v4(), &facts).await.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let entry = planner.entries.lock().await[&user].clone();
        entry.lock().await.as_mut().unwrap().attempted -= INTERVAL;
        assert!(planner.select(user, &facts).await.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // A stale plan cannot render an event no longer in the authorized input.
        assert!(planner.select(user, &facts[1..]).await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
