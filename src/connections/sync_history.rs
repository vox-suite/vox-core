use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ConnectionService, Provider, Result, sync_status::SyncCounts};
use crate::{backend, column, stmt};

#[derive(Serialize)]
pub struct SyncRun {
    id: Uuid,
    account: String,
    account_instance_id: Uuid,
    origin: String,
    started_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    state: String,
    error_code: Option<String>,
    counts: Option<SyncCounts>,
    steps: Value,
}

impl ConnectionService {
    pub async fn sync_runs(&self, tenant: Uuid, provider: Provider) -> Result<Vec<SyncRun>> {
        let rows = self
            .storage
            .admin
            .query_all(stmt(
                "SELECT r.id, r.instance_id, COALESCE(a.display_name, a.account_id) AS account,
                        r.origin, r.started_at, r.deadline, COALESCE(r.finished_at,
                            CASE WHEN r.deadline <= now() THEN r.deadline END) AS finished_at,
                        CASE WHEN r.finished_at IS NULL AND r.deadline > now() THEN 'running'
                             WHEN r.finished_at IS NULL OR r.error_code = 'interrupted' THEN 'interrupted'
                             WHEN r.error_code = 'paused' THEN 'paused'
                             WHEN r.error_code IS NOT NULL THEN 'failed'
                             ELSE 'succeeded' END AS state,
                        COALESCE(r.error_code,
                            CASE WHEN r.finished_at IS NULL AND r.deadline <= now()
                                 THEN 'interrupted' END) AS error_code,
                        r.counts, r.steps
                 FROM vox_connectors.sync_runs r
                 JOIN vox_connectors.accounts a USING (tenant_id, instance_id)
                 JOIN vox_storage.bindings b USING (tenant_id, instance_id)
                 WHERE r.tenant_id = $1 AND a.provider = $2 AND b.active
                 ORDER BY (r.finished_at IS NULL AND r.deadline > now()) DESC,
                          r.started_at DESC, r.id
                 LIMIT 30",
                [tenant.into(), provider.module().into()],
            ))
            .await
            .map_err(backend)?;
        rows.iter()
            .map(|row| {
                Ok(SyncRun {
                    id: column(row, "id")?,
                    account: column(row, "account")?,
                    account_instance_id: column(row, "instance_id")?,
                    origin: column(row, "origin")?,
                    started_at: column(row, "started_at")?,
                    deadline: column(row, "deadline")?,
                    finished_at: column(row, "finished_at")?,
                    state: column(row, "state")?,
                    error_code: column(row, "error_code")?,
                    counts: column::<Option<Value>>(row, "counts")?
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|_| vox_connections::StorageError::Backend)?,
                    steps: column(row, "steps")?,
                })
            })
            .collect()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Scanning,
    Resuming,
    PageSaved,
    UnitCompleted,
    Paused,
}

#[derive(Deserialize, Serialize)]
struct Step {
    stage: Stage,
    unit: String,
    page: u32,
    completed: u32,
    total: u32,
    counts: SyncCounts,
}

/// Read only the reserved, typed activity sidecar. A cursor and provider data stay private.
pub(super) fn checkpoint_step(checkpoint: Option<&Value>) -> Option<Value> {
    let step: Step = serde_json::from_value(checkpoint?.get("_activity")?.clone()).ok()?;
    let valid_name = |value: &str| {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.~".contains(&byte))
    };
    if step.page == 0 || step.completed > step.total || !step.unit.split('/').all(valid_name) {
        return None;
    }
    Some(json!([{ "at": Utc::now(), "detail": step }]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_exposes_only_normalized_progress() {
        let cursor = json!({
            "cursor": "private cursor",
            "_activity": {
                "stage": "page_saved", "unit": "owner/repo", "page": 2,
                "completed": 1, "total": 3, "counts": {"fetched": 3, "changed": 2, "skipped": 1},
                "provider_response": "private data"
            }
        });
        let public = checkpoint_step(Some(&cursor)).unwrap();
        assert_eq!(public[0]["detail"]["stage"], "page_saved");
        let encoded = public.to_string();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains("provider_response"));

        let mut invalid = cursor;
        invalid["_activity"]["unit"] = json!("owner/repo?secret=token");
        assert!(checkpoint_step(Some(&invalid)).is_none());
    }
}
