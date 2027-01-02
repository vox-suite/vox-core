//! Owner-only Blueprint reads and calendar actions. Keep provider secrets and event IDs in Core.
use super::{ConnectionError, ConnectionService, Provider, Result, memory::chat::Projection};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use vox_connections::{ReadRecords, RecordQuery, StorageError, providers::ProviderError};

fn invalid() -> ConnectionError {
    StorageError::Invalid("Invalid Blueprint request".into()).into()
}
fn denied() -> ConnectionError {
    StorageError::Denied.into()
}

fn reader(provider: Provider) -> Result<&'static str> {
    Ok(match provider {
        Provider::GoogleCalendar => "get_calendar_events",
        Provider::Github => "get_commits_and_pull_requests",
        Provider::DevRev => "get_assigned_work",
        _ => return Err(denied()),
    })
}
fn project(provider: Provider, id: Uuid, data: &Value) -> Option<Value> {
    let title = data["title"].as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let (group, at, note) = match provider {
        Provider::GoogleCalendar => {
            if data["status"] == "cancelled" {
                return None;
            }
            (
                data["status"].as_str()?,
                &data["start_at"],
                data["location"]
                    .as_str()
                    .or_else(|| data["start_date"].as_str())
                    .unwrap_or("")
                    .to_owned(),
            )
        }
        Provider::Github => (
            data["kind"].as_str()?,
            &data["occurred_at"],
            format!(
                "{} · +{} / −{}{}",
                data["repository"].as_str()?,
                data["additions"].as_str()?,
                data["deletions"].as_str()?,
                data["pr_state"]
                    .as_str()
                    .map(|s| format!(" · {s}"))
                    .unwrap_or_default()
            ),
        ),
        Provider::DevRev => (
            data["kind"].as_str()?,
            &data["modified_at"],
            data["display_id"].as_str().unwrap_or("").to_owned(),
        ),
        _ => return None,
    };
    let mut row = json!({"id":id,"label":title.chars().take(900).collect::<String>(),"group":group,"note":note.chars().take(500).collect::<String>()});
    if at.is_string() {
        row["at"] = at.clone();
    }
    if provider == Provider::GoogleCalendar
        && data["all_day"] == false
        && data["end_at"].is_string()
    {
        row["end"] = data["end_at"].clone();
    }
    Some(row)
}

impl ConnectionService {
    pub async fn blueprint_accounts(&self, t: Uuid, provider: Provider) -> Result<Vec<Value>> {
        reader(provider)?;
        if self.provider_availability()[provider.module()] != true {
            return Ok(vec![]);
        }
        let mut accounts = Vec::new();
        for a in self
            .list_accounts(t)
            .await?
            .into_iter()
            .filter(|a| a.provider == provider)
        {
            self.connector_scope(t, provider, a.instance_id).await?;
            let label = a
                .display_name
                .filter(|x| !x.trim().is_empty())
                .unwrap_or(a.account_id);
            accounts.push((a.instance_id, label));
        }
        Ok(accounts
            .iter()
            .map(|(id, name)| {
                let label = if accounts.iter().any(|(other, n)| other != id && n == name) {
                    format!("{name} · {}", &id.simple().to_string()[..8])
                } else {
                    name.clone()
                };
                json!({"id":id,"label":label})
            })
            .collect())
    }
    async fn records_for(
        &self,
        t: Uuid,
        provider: Provider,
        instance: Uuid,
        record_id: Option<Uuid>,
    ) -> Result<Vec<vox_connections::Record>> {
        let scope = self.connector_scope(t, provider, instance).await?;
        let op = provider
            .spec()
            .named_function::<ReadRecords>(reader(provider)?)?;
        let page = op
            .invoke(
                &scope,
                &RecordQuery {
                    instance_id: instance,
                    record_id,
                    cursor: None,
                    limit: if record_id.is_none() { Some(50) } else { None },
                },
            )
            .await?;
        Ok(page.page.records)
    }
    pub async fn blueprint_records(
        &self,
        t: Uuid,
        provider: Provider,
        instance: Uuid,
    ) -> Result<Vec<Value>> {
        if !self
            .blueprint_accounts(t, provider)
            .await?
            .iter()
            .any(|a| a["id"] == json!(instance))
        {
            return Err(denied());
        }
        let records = self.records_for(t, provider, instance, None).await?;
        Ok(records
            .iter()
            .filter_map(|r| project(provider, r.receipt.source.record_id, &json!(r.data)))
            .collect())
    }
    pub async fn blueprint_memory(&self, t: Uuid, subject: &str) -> Result<Value> {
        if subject.trim().is_empty() || subject.len() > 4096 {
            return Err(invalid());
        }
        self.check_memory_review(t).await?;
        let memory = self.memory(t)?;
        let grant = memory.chat_grant().await?.ok_or_else(denied)?;
        let projection = memory
            .snapshot(grant, Projection::Context)
            .await?
            .context(subject, None);
        if !projection.current() || memory.chat_grant().await? != Some(grant) {
            return Err(denied());
        }
        Ok(
            json!({"facts":projection.facts,"ambiguous":projection.ambiguous,"generation":grant.generation,"expires":projection.expires}),
        )
    }
}
const EVENTS: &str = "https://www.googleapis.com/calendar/v3/calendars/primary/events";
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CalendarCommand {
    Accounts,
    Access {
        instance: Uuid,
    },
    Disable {
        instance: Uuid,
    },
    Authorize {
        instance: Uuid,
    },
    Create {
        instance: Uuid,
        request_id: Uuid,
        title: String,
        start: DateTime<Utc>,
        minutes: i64,
    },
    Inspect {
        instance: Uuid,
        record: Uuid,
    },
    Move {
        instance: Uuid,
        record: Uuid,
        etag: String,
        start: DateTime<Utc>,
        minutes: i64,
    },
}
fn single(event: &Value) -> Result<Value> {
    if event["status"] != "confirmed"
        || event["organizer"]["self"] != true
        || event["locked"] == true
        || event["attendeesOmitted"] == true
        || !event["recurringEventId"].is_null()
        || !event["recurrence"].is_null()
        || event["eventType"].as_str().is_some_and(|k| k != "default")
        || event["attendees"].as_array().is_some_and(|a| !a.is_empty())
    {
        return Err(denied());
    }
    let time = |k: &str| {
        serde_json::from_value::<DateTime<Utc>>(event[k]["dateTime"].clone()).map_err(|_| invalid())
    };
    let start = time("start")?;
    let end = time("end")?;
    Ok(
        json!({"etag":event["etag"].as_str().ok_or_else(invalid)?,"title":event["summary"].as_str().unwrap_or("Untitled"),"start":start,"end":end}),
    )
}
fn dates(start: DateTime<Utc>, minutes: i64) -> Result<Value> {
    if !(1..=1440).contains(&minutes) {
        return Err(invalid());
    }
    let end = start
        .checked_add_signed(TimeDelta::minutes(minutes))
        .ok_or_else(invalid)?;
    Ok(json!({"start":{"dateTime":start},"end":{"dateTime":end}}))
}
async fn response(response: reqwest::Response) -> Result<Value> {
    match response.status().as_u16() {
        200 | 201 => response
            .json()
            .await
            .map_err(|_| ProviderError::Response.into()),
        401 | 403 => Err(ProviderError::ReconnectRequired.into()),
        409 | 412 => Err(StorageError::Conflict.into()),
        _ => Err(ProviderError::Request.into()),
    }
}
async fn apply_event(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    command: CalendarCommand,
    event_id: Option<&str>,
) -> Result<Value> {
    let get = |id: &str| client.get(format!("{base}/{id}")).bearer_auth(token);
    let (id, expected, reply) = match command {
        CalendarCommand::Create {
            request_id,
            title,
            start,
            minutes,
            ..
        } => {
            if request_id.is_nil()
                || title.trim().is_empty()
                || title.chars().count() > 160
                || title.chars().any(char::is_control)
            {
                return Err(invalid());
            }
            let id = request_id.simple().to_string();
            let mut body = dates(start, minutes)?;
            body["summary"] = json!(title.trim());
            body["id"] = json!(id);
            let result = client
                .post(base)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .map_err(|_| ProviderError::Request)?;
            let reply = if result.status().as_u16() == 409 {
                get(&id).send().await.map_err(|_| ProviderError::Request)?
            } else {
                result
            };
            (id, body, reply)
        }
        other => {
            let id = event_id
                .filter(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                })
                .ok_or_else(invalid)?;
            let event = response(get(id).send().await.map_err(|_| ProviderError::Request)?).await?;
            if event["id"] != id {
                return Err(invalid());
            }
            let preview = single(&event)?;
            if matches!(other, CalendarCommand::Inspect { .. }) {
                return Ok(preview);
            }
            let CalendarCommand::Move {
                etag,
                start,
                minutes,
                ..
            } = other
            else {
                return Err(invalid());
            };
            if etag.is_empty() || preview["etag"] != etag {
                return Err(StorageError::Conflict.into());
            }
            let body = dates(start, minutes)?;
            let reply = client
                .patch(format!("{base}/{id}"))
                .header("If-Match", etag)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .map_err(|_| ProviderError::Request)?;
            (id.to_owned(), body, reply)
        }
    };
    let saved = response(reply).await?;
    let receipt = single(&saved)?;
    if saved["id"] != id
        || receipt["start"] != expected["start"]["dateTime"]
        || receipt["end"] != expected["end"]["dateTime"]
        || (expected["summary"].is_string() && expected["summary"] != receipt["title"])
    {
        return Err(StorageError::Conflict.into());
    }
    Ok(receipt)
}
impl ConnectionService {
    pub async fn blueprint_calendar(
        self: &std::sync::Arc<Self>,
        t: Uuid,
        cmd: CalendarCommand,
    ) -> Result<Value> {
        use CalendarCommand::*;
        self.check_calendar_action(t).await?;
        let provider = Provider::GoogleCalendar;
        let accounts = self.blueprint_accounts(t, provider).await?;
        let instance = match &cmd {
            Accounts => return Ok(json!({"accounts":accounts})),
            Disable { instance }
            | Authorize { instance }
            | Access { instance }
            | Create { instance, .. }
            | Move { instance, .. }
            | Inspect { instance, .. } => *instance,
        };
        if !accounts.iter().any(|a| a["id"] == json!(instance)) {
            return Err(denied());
        }
        let record = match &cmd {
            Move { record, .. } | Inspect { record, .. } => Some(*record),
            _ => None,
        };
        if matches!(cmd, Disable { .. }) {
            self.account_credentials(t, instance, false, true).await?;
            return Ok(json!({"enabled":false}));
        }
        if matches!(cmd, Authorize { .. }) {
            return Ok(json!(
                self.begin_authorization(t, provider, Some(instance))
                    .await?
            ));
        }
        let (a, credentials) = self.credentials(t, instance, false).await?;
        if a.provider != provider {
            return Err(denied());
        }
        if matches!(cmd, Access { .. }) {
            return Ok(json!({"enabled":credentials.calendar_write}));
        }
        if !credentials.calendar_write {
            return Err(denied());
        }
        let records = if let Some(id) = record {
            self.records_for(t, provider, instance, Some(id)).await?
        } else {
            vec![]
        };
        let event_id = records
            .first()
            .and_then(|r| r.data.get("event_id")?.as_str());
        let writing = !matches!(cmd, Inspect { .. });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ProviderError::Configuration)?;
        let result = apply_event(&client, EVENTS, &credentials.access_token, cmd, event_id).await?;
        if writing {
            let _ = self.start_sync(t, instance).await;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
