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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    layout: Layout,
    items: Vec<String>,
}

fn choices(facts: &[Fact]) -> std::collections::BTreeMap<String, Block> {
    let mut options = std::collections::BTreeMap::new();
    for (fact, data) in facts.iter().enumerate() {
        let mut add = |name, component| {
            options.insert(format!("{name}_{fact}"), Block { fact, component });
        };
        if data.at.is_some() {
            add("agenda", Component::Agenda);
        } else {
            add("stat", Component::Stat);
            if data.bins.is_some() {
                add("bars", Component::Bars);
            }
        }
    }
    options
}

impl Selection {
    fn resolve(
        self,
        options: &std::collections::BTreeMap<String, Block>,
        facts: &[Fact],
    ) -> Option<Plan> {
        if !(1..=3).contains(&self.items.len()) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for key in self.items {
            let item = options.get(&key)?;
            // Two display styles can refer to one fact. Keep the first choice.
            if seen.insert(item.fact) {
                items.push(item.clone());
            }
        }
        Plan {
            layout: self.layout,
            items,
        }
        .validate(facts)
    }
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
        let options = choices(facts);
        let prompt = format!(
            "Design a personal Home strip. Return 1-3 distinct highlights in importance order. \
             Prefer imminent plans, meaningful patterns and actionable exceptions. No required sources. \
             Use row for peers, lead to emphasize first or stack for an agenda. \
             Pick allowed component_index keys only, one per zero-based index. \
             Rows [source,measure,value,six four-hour counts,next UTC minute]. \
             Minutes and events are today so far, upcoming and due are next 24h. Now UTC minute {}. Rows: {}",
            Utc::now().timestamp() / 60,
            signature
        );
        let schema = json!({
            "type":"object", "required":["layout","items"],
            "properties":{
                "layout":{"type":"string","enum":["row","lead","stack"]},
                "items":{"type":"array","minItems":1,"maxItems":facts.len().min(3),
                    "items":{"type":"string","enum":options.keys().collect::<Vec<_>>()}
                }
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
        serde_json::from_str::<Selection>(text)
            .ok()?
            .resolve(&options, facts)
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
pub(super) async fn widgets(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    Json(day): Json<home::Day>,
) -> Result<([(&'static str, &'static str); 1], Json<Value>), ApiError> {
    let data = home::widgets(&state.service, tenant, Utc::now(), day).await?;
    Ok(([("cache-control", "private, no-store")], Json(data)))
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

    #[test]
    fn counts_never_offer_agenda_and_two_styles_cannot_repeat_a_fact() {
        let mut facts = sample();
        facts[0].measure = Measure::Suggested;
        facts[0].at = None;
        facts[0].title = None;
        let options = choices(&facts);
        assert!(!options.contains_key("agenda_0"));
        assert!(
            Selection {
                layout: Layout::Lead,
                items: vec!["agenda_0".into()]
            }
            .resolve(&options, &facts)
            .is_none()
        );
        let plan = Selection {
            layout: Layout::Row,
            items: vec!["stat_0".into(), "bars_1".into(), "stat_1".into()],
        }
        .resolve(&options, &facts)
        .unwrap();
        assert_eq!(plan.items.len(), 2);
        assert!(matches!(plan.items[1].component, Component::Bars));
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
                let keys=&body["generationConfig"]["responseJsonSchema"]["properties"]["items"]["items"]["enum"];
                let plan=if keys.as_array().unwrap().len()==3 {
                    assert_eq!(keys,&json!(["agenda_0","bars_1","stat_1"]));
                    json!({"layout":"lead","items":["bars_1","agenda_0"]})
                } else {
                    json!({"layout":"lead","items":["bars_0","agenda_0"]})
                };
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
