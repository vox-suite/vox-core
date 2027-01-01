//! Only this small configuration document is readable. Entry keys remain offline.
use super::ConnectionService;
use crate::kram::{self, ACTIONS};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use vox_connections::{Create, Receipt, Result, Storage, StorageError, Update};

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    id: Uuid,
    name: String,
    icon: String,
    mode: String,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    why: String,
    #[serde(default)]
    options: Vec<String>,
}
#[derive(Serialize, Deserialize)]
pub struct Action {
    #[serde(flatten)]
    definition: Definition,
    last_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Add(Definition),
    Hide(Uuid),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    action_id: Uuid,
    operation_id: Uuid,
    occurred_at: DateTime<Utc>,
    time_zone: String,
    source: String,
    value: Option<serde_json::Number>,
}
impl Capture {
    pub fn is_mac_widget(&self) -> bool {
        self.source == "mac_widget"
    }
}
fn invalid() -> StorageError {
    StorageError::Invalid("Invalid action settings or value".into())
}
fn valid(s: &str, limit: usize) -> bool {
    !s.is_empty() && s.trim() == s && s.chars().count() <= limit && !s.chars().any(char::is_control)
}
impl Definition {
    fn validate(&self) -> Result<()> {
        if self.id.is_nil()
            || !valid(&self.name, 80)
            || !valid(&self.icon, 32)
            || !self
                .icon
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c == b'_')
            || !(self.why.is_empty() || valid(&self.why, 512))
            || !matches!(
                self.mode.as_str(),
                "mark" | "count" | "measure" | "time" | "pick"
            )
            || (if self.mode == "measure" {
                !valid(&self.unit, 24)
            } else {
                !self.unit.is_empty()
            })
            || (if self.mode == "pick" {
                !(2..=24).contains(&self.options.len())
                    || self
                        .options
                        .iter()
                        .enumerate()
                        .any(|(i, s)| !valid(s, 64) || self.options[..i].contains(s))
            } else {
                !self.options.is_empty()
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
    fn entry(&self, input: &Capture) -> Result<(kram::Entry, serde_json::Value)> {
        let n = input.value.as_ref().and_then(|n| n.as_u64());
        let mut detail = json!({"id":self.id,"mode":self.mode,"icon":self.icon});
        let (kind, unit, amount) = match self.mode.as_str() {
            "mark" if input.value.is_none() => ("once", None, None),
            "count" if n.is_some() => ("amount", Some("count"), input.value.clone()),
            "measure" => ("amount", Some(self.unit.as_str()), input.value.clone()),
            "time" if n.is_some() => ("duration", Some("minute"), input.value.clone()),
            "pick" => {
                let option = self
                    .options
                    .get(n.ok_or_else(invalid)? as usize)
                    .ok_or_else(invalid)?;
                detail["choice"] = json!(option);
                ("once", None, None)
            }
            _ => return Err(invalid()),
        };
        let entry=serde_json::from_value(json!({"operation_id":input.operation_id,"occurred_at":input.occurred_at,
           "time_zone":input.time_zone,"source":input.source,"kind":format!("custom.{kind}"),"activity":self.name,
           "amount":amount,"unit":unit,"why":self.why})).map_err(|_|invalid())?;
        Ok((entry, detail))
    }
}
const TICKET: &str = "vox.actions.widget.v1";
impl ConnectionService {
    pub fn widget_ticket(&self, owner: Uuid) -> Result<String> {
        let expires = Utc::now().timestamp() + 86400;
        self.cipher
            .seal(TICKET, &(owner, expires))
            .map(|v| B64.encode(v))
            .map_err(|_| StorageError::Backend)
    }
    pub fn widget_owner(&self, ticket: &str) -> Result<Uuid> {
        let (owner, expires): (Uuid, i64) = self
            .cipher
            .open(
                TICKET,
                B64.decode(ticket).map_err(|_| StorageError::Denied)?,
            )
            .map_err(|_| StorageError::Denied)?;
        if Utc::now().timestamp() >= expires {
            return Err(StorageError::Denied);
        }
        Ok(owner)
    }
    async fn settings(
        &self,
        owner: Uuid,
    ) -> Result<(Vec<Action>, Option<Receipt>, crate::ScopedStorage)> {
        crate::modules::spec(kram::MODULE)
            .ok_or(StorageError::NotFound)?
            .function::<kram::List>()?;
        let scope = kram::scope(&self.storage, owner).await?;
        let Some(record) = scope.list(ACTIONS, None, 1).await?.records.pop() else {
            return Ok((vec![], None, scope));
        };
        let encrypted = B64
            .decode(
                record.data["sealed"]
                    .as_str()
                    .ok_or(StorageError::Backend)?,
            )
            .map_err(|_| StorageError::Backend)?;
        let items = self
            .cipher
            .open(&format!("actions:{owner}"), encrypted)
            .map_err(|_| StorageError::Backend)?;
        Ok((items, Some(record.receipt), scope))
    }
    pub async fn actions(&self, owner: Uuid) -> Result<Vec<Action>> {
        Ok(self
            .settings(owner)
            .await?
            .0
            .into_iter()
            .filter(|a| !a.hidden)
            .collect())
    }
    // Compare-and-swap keeps concurrent captures monotone. The instance ID is
    // the singleton creation key, even when two devices both see an empty list.
    async fn modify_actions(
        &self,
        owner: Uuid,
        apply: impl Fn(&mut Vec<Action>) -> Result<bool>,
    ) -> Result<()> {
        crate::modules::spec(kram::MODULE)
            .ok_or(StorageError::NotFound)?
            .function::<kram::Configure>()?;
        for _ in 0..8 {
            let (mut items, receipt, scope) = self.settings(owner).await?;
            if !apply(&mut items)? {
                return Ok(());
            }
            let sealed = self
                .cipher
                .seal(&format!("actions:{owner}"), &items)
                .map_err(|_| StorageError::Backend)?;
            let data = [("sealed".into(), json!(B64.encode(sealed)))]
                .into_iter()
                .collect();
            let result = if let Some(r) = receipt {
                scope
                    .update(
                        ACTIONS,
                        r.source.record_id,
                        Update {
                            operation_id: Uuid::new_v4(),
                            expected_revision: r.revision,
                            schema_version: 1,
                            data,
                        },
                    )
                    .await
            } else {
                scope
                    .create(
                        ACTIONS,
                        Create {
                            operation_id: scope.instance,
                            schema_version: 1,
                            data,
                        },
                    )
                    .await
            };
            match result {
                Ok(_) => return Ok(()),
                Err(StorageError::Conflict | StorageError::OperationConflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(StorageError::Conflict)
    }
    pub async fn configure_actions(&self, owner: Uuid, change: Change) -> Result<Vec<Action>> {
        self.modify_actions(owner, |items| {
            match &change {
                Change::Add(d) => {
                    d.validate()?;
                    if let Some(a) = items.iter().find(|a| a.definition.id == d.id) {
                        return if a.definition == *d {
                            Ok(false)
                        } else {
                            Err(StorageError::Conflict)
                        };
                    }
                    if items.len() >= 256 {
                        return Err(invalid());
                    }
                    items.push(Action {
                        definition: d.clone(),
                        last_at: None,
                        hidden: false,
                    })
                }
                Change::Hide(id) => {
                    let a = items
                        .iter_mut()
                        .find(|a| a.definition.id == *id)
                        .ok_or(StorageError::NotFound)?;
                    if a.hidden {
                        return Ok(false);
                    }
                    a.hidden = true;
                }
            }
            Ok(true)
        })
        .await?;
        self.actions(owner).await
    }
    pub async fn finish_action(&self, owner: Uuid, input: Capture) -> Result<()> {
        if input.occurred_at > Utc::now() + chrono::Duration::minutes(10) {
            return Err(invalid());
        }
        let items = self.settings(owner).await?.0;
        let d = &items
            .iter()
            .find(|a| a.definition.id == input.action_id)
            .ok_or_else(invalid)?
            .definition;
        let (entry, detail) = d.entry(&input)?;
        kram::append(
            &self.storage,
            self.kram.as_ref().ok_or(StorageError::Backend)?,
            owner,
            entry,
            Some(detail),
        )
        .await?;
        // Retry with the original operation ID if updating the timestamp fails.
        self.modify_actions(owner, |items| {
            let item = items
                .iter_mut()
                .find(|a| a.definition.id == input.action_id)
                .ok_or_else(invalid)?;
            if item.last_at >= Some(input.occurred_at) {
                return Ok(false);
            }
            item.last_at = Some(input.occurred_at);
            Ok(true)
        })
        .await
    }
}
