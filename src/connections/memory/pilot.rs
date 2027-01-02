//! Optional agent cohort. Only aggregate counts and keyed, content-free operation receipts.
use super::chat::{ContextData, Grant};
use super::*;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Counts {
    events: BTreeMap<&'static str, u64>,
}

pub(crate) struct Pilot {
    accounts: HashSet<Uuid>,
    counts: Mutex<Counts>,
}
impl Pilot {
    pub(super) fn contains(&self, owner: Uuid) -> bool {
        self.accounts.contains(&owner)
    }
    pub(super) fn drain(&self) -> Option<BTreeMap<&'static str, u64>> {
        let mut counts = self.counts.lock().ok()?;
        (!counts.events.is_empty()).then(|| std::mem::take(&mut counts.events))
    }
}

impl ConnectionService {
    // Unset preserves the original flags. A configured empty list pauses
    // agent access for everyone without taking away owner management.
    pub fn with_memory_pilot(mut self, ids: &str) -> Result<Self> {
        let mut accounts = HashSet::new();
        if !ids.trim().is_empty() {
            for raw in ids.split(',') {
                let id = Uuid::parse_str(raw.trim()).map_err(|_| invalid())?;
                if id.is_nil() {
                    return Err(invalid());
                }
                accounts.insert(id);
            }
        }
        self.memory_pilot = Some(Pilot {
            accounts,
            counts: Mutex::default(),
        });
        Ok(self)
    }
    pub fn watch_memory_pilot(self: &Arc<Self>) {
        if self.memory_pilot.is_none() {
            return;
        }
        let service = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(service) = service.upgrade() else {
                    break;
                };
                if let Some(counts) = service.memory_pilot.as_ref().and_then(Pilot::drain) {
                    eprintln!("{}", json!({"event":"memory_pilot","counts":counts}));
                }
            }
        });
    }
}

#[derive(Deserialize, Serialize)]
struct Proof {
    grant: Grant,
    id: Uuid,
    until: i64,
    newest: Option<i64>,
    voice: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Rating {
    Helpful,
    Wrong,
    Missed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Feedback {
    token: String,
    rating: Rating,
    session_ms: u64,
}

impl Memory<'_> {
    fn pilot(&self) -> Option<&Pilot> {
        self.service
            .memory_pilot
            .as_ref()
            .filter(|p| p.contains(self.owner) && self.service.memory_chat_enabled(self.owner))
    }
    pub(crate) fn count(&self, event: &'static str) {
        if let Some(pilot) = self.pilot()
            && let Ok(mut counts) = pilot.counts.lock()
        {
            *counts.events.entry(event).or_default() += 1;
        }
    }

    fn feedback_context(&self) -> String {
        format!("vox.memory.feedback.v1:{}", self.owner)
    }

    pub(crate) fn offer_feedback(
        &self,
        grant: Grant,
        context: &ContextData,
        voice: bool,
        fields: &mut Value,
    ) {
        if self.pilot().is_none() || handler::<Rate>().is_err() {
            return;
        }
        let limit = Utc::now() + chrono::TimeDelta::minutes(15);
        let proof = Proof {
            grant,
            id: Uuid::new_v4(),
            until: context
                .expires
                .unwrap_or(limit)
                .min(limit)
                .timestamp_millis(),
            newest: context.newest.map(|t| t.timestamp_millis()),
            voice,
        };
        if let Ok(bytes) = self.service.cipher.seal(&self.feedback_context(), &proof) {
            fields["memory_feedback"] = json!(STANDARD.encode(bytes));
        }
    }

    pub async fn rate(&self, feedback: Feedback) -> Result<()> {
        let mode = handler::<Rate>()?.mode();
        let pilot = self.pilot().ok_or(StorageError::Denied)?;
        if feedback.token.len() > 1024 {
            return Err(invalid());
        }
        let proof: Proof = self
            .service
            .cipher
            .open(
                &self.feedback_context(),
                STANDARD.decode(feedback.token).map_err(|_| invalid())?,
            )
            .map_err(|_| StorageError::Denied)?;
        if proof.voice && !self.service.memory_voice_enabled(self.owner) {
            return Err(StorageError::Denied);
        }
        let now = Utc::now().timestamp_millis();
        if proof.until <= now {
            return Err(StorageError::Conflict);
        }
        let event = match (feedback.rating, proof.newest) {
            (Rating::Helpful, Some(_)) => "helpful",
            (Rating::Wrong, Some(_)) => "wrong",
            (Rating::Missed, None) => "missed",
            _ => return Err(invalid()),
        };
        let scope = self.verified_scope(proof.grant).await?;
        let fp = hmac::sign(
            &self.service.memory_key,
            format!("feedback:{}:{event}", proof.id).as_bytes(),
        );
        let store = Store::open(&scope, mode).await?;
        if !store
            .rate(
                proof.id,
                fp.as_ref().to_vec(),
                proof.grant.generation,
                proof.until,
            )
            .await?
        {
            return Ok(());
        }
        let mut counts = pilot.counts.lock().map_err(|_| StorageError::Backend)?;
        *counts.events.entry(event).or_default() += 1;
        // A conservative proxy for return use. Never store an app/session ID.
        if event == "helpful"
            && proof.newest.is_some_and(|t| {
                now.saturating_sub(t) > 0
                    && (now - t) as u64 > feedback.session_ms.saturating_add(60_000)
            })
        {
            *counts.events.entry("helpful_prior_session").or_default() += 1;
        }
        Ok(())
    }
}
