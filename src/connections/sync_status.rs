use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;
use vox_connections::providers::{ProviderError, SyncReport};

use super::{ConnectedAccount, ConnectionError, ConnectionService, Result};
use crate::{
    activity::{Activity, TenantActivity},
    backend, column, stmt,
};

#[derive(Debug, Serialize)]
pub struct AccountStatus {
    #[serde(flatten)]
    pub account: ConnectedAccount,
    pub sync_state: String,
    pub sync_error: Option<String>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub sync_counts: Option<SyncCounts>,
    pub last_record_change_id: Option<Uuid>,
    pub last_record_change_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncCounts {
    fetched: usize,
    changed: usize,
    skipped: usize,
}

impl From<SyncReport> for SyncCounts {
    fn from(report: SyncReport) -> Self {
        Self {
            fetched: report.fetched,
            changed: report.changed,
            skipped: report.skipped,
        }
    }
}

impl ConnectionService {
    pub fn subscribe_activity(&self) -> broadcast::Receiver<TenantActivity> {
        self.storage.activity.subscribe()
    }

    pub fn publish_agent_trace(&self, tenant: Uuid, step: crate::activity::AgentTrace) {
        self.storage
            .activity
            .publish(tenant, Activity::AgentTrace { step });
    }

    pub async fn storage_edges(&self, tenant: Uuid) -> Result<Vec<crate::policy::TopologyEdge>> {
        let mut edges = self.storage.storage_edges(tenant).await?;
        if !self.memory_enabled() {
            for edge in &mut edges {
                edge.restrict_to_cleanup(super::memory::MODULE, super::memory::ITEMS);
            }
        }
        Ok(edges)
    }

    pub fn provider_availability(&self) -> serde_json::Value {
        serde_json::json!({
            "fold": super::fold::enabled(),
            "spotify": self.spotify.is_some(),
            "playstation": self.playstation.is_some(),
            "google_calendar": self.google.is_some(),
            "gmail": self.google.is_some() && self.gmail_enabled,
            "devrev": self.devrev.is_some(),
            "github": self.github.is_some(),
            "steam": self.steam.is_some(),
            "youtube": true,
        })
    }

    pub(super) async fn provider_statuses(
        &self,
        tenant: Uuid,
        provider: super::Provider,
        instance: Option<Uuid>,
    ) -> Result<Vec<vox_connections::StatusSource>> {
        let rows = self.storage.admin.query_all(stmt(
            "SELECT a.instance_id, a.last_synced_at,
                CASE WHEN a.sync_state = 'running' AND a.sync_deadline <= now()
                    THEN 'failed' ELSE a.sync_state END AS state
             FROM vox_connectors.accounts a JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND a.provider = $2 AND b.active
               AND ($3::uuid IS NULL OR a.instance_id = $3) ORDER BY a.account_id",
            [tenant.into(), provider.module().into(), instance.into()],
        )).await.map_err(backend)?;
        rows.iter()
            .map(|row| {
                Ok(vox_connections::StatusSource {
                    instance_id: column(row, "instance_id")?,
                    state: column(row, "state")?,
                    last_synced_at: column(row, "last_synced_at")?,
                })
            })
            .collect()
    }

    pub async fn account_statuses(&self, tenant: Uuid) -> Result<Vec<AccountStatus>> {
        let rows = crate::read::rows(&self.storage.admin,stmt(
            "SELECT a.instance_id, a.provider, a.account_id, a.display_name, a.sync_counts, a.last_attempt_at, a.last_synced_at,
             latest.id AS last_record_change_id, latest.recorded_at AS last_record_change_at,
             CASE WHEN a.sync_state = 'running' AND a.sync_deadline <= now() THEN 'failed' ELSE a.sync_state END AS sync_state,
             CASE WHEN a.sync_state = 'running' AND a.sync_deadline <= now() THEN 'interrupted' ELSE a.sync_error END AS sync_error
             FROM vox_connectors.accounts a JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             LEFT JOIN LATERAL (
                 SELECT c.id, c.recorded_at FROM vox_storage.changes c
                 WHERE c.tenant_id = a.tenant_id AND c.instance_id = a.instance_id AND c.recorded_at IS NOT NULL
                 ORDER BY c.recorded_at DESC, c.id DESC LIMIT 1
             ) latest ON true
             WHERE a.tenant_id = $1 AND b.active ORDER BY a.provider, a.account_id",
            [tenant.into()],
        )).await?;
        rows.iter()
            .map(|row| {
                let counts: Option<serde_json::Value> = column(row, "sync_counts")?;
                Ok(AccountStatus {
                    account: ConnectedAccount::from_row(row)?,
                    sync_state: column(row, "sync_state")?,
                    sync_error: column(row, "sync_error")?,
                    last_attempt_at: column(row, "last_attempt_at")?,
                    last_synced_at: column(row, "last_synced_at")?,
                    last_record_change_id: column(row, "last_record_change_id")?,
                    last_record_change_at: column(row, "last_record_change_at")?,
                    sync_counts: counts
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|_| vox_connections::StorageError::Backend)?,
                })
            })
            .collect()
    }

    /// Reserve the account's sync slot before returning, so concurrent requests see the same run.
    pub async fn start_sync(self: &Arc<Self>, tenant: Uuid, instance: Uuid) -> Result<()> {
        self.start_job(tenant, instance, None, "manual").await
    }

    pub(super) async fn start_job(
        self: &Arc<Self>,
        tenant: Uuid,
        instance: Uuid,
        import: Option<(super::Provider, String)>,
        origin: &str,
    ) -> Result<()> {
        let run = Uuid::new_v4();
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "WITH active_account AS (
               SELECT a.instance_id, ($4 OR COALESCE((c.contract->>'sync_to_database')::boolean, TRUE)) AS permitted
               FROM vox_connectors.accounts a
               LEFT JOIN vox_connectors.module_contracts c
                 ON c.tenant_id = a.tenant_id AND c.module = a.provider
               JOIN vox_storage.bindings b ON b.tenant_id = a.tenant_id AND b.instance_id = a.instance_id
               WHERE a.tenant_id = $1 AND a.instance_id = $2 AND b.active
                 AND ($4 OR a.provider <> 'playstation' OR a.account_id <> 'import')
             ), claimed AS (
               UPDATE vox_connectors.accounts SET sync_run_id = $3,
                 sync_deadline = now() + interval '8 minutes', sync_state = 'running',
                 last_attempt_at = now(), sync_error = NULL
               WHERE tenant_id = $1 AND instance_id IN (SELECT instance_id FROM active_account WHERE permitted)
                 AND (sync_state <> 'running' OR sync_deadline <= now())
               RETURNING tenant_id, instance_id, last_attempt_at, sync_deadline
             ), recorded AS (
               INSERT INTO vox_connectors.sync_runs (id, tenant_id, instance_id, origin, started_at, deadline)
               SELECT $3, tenant_id, instance_id, $5, last_attempt_at, sync_deadline FROM claimed
             ), pruned AS (
               DELETE FROM vox_connectors.sync_runs
               WHERE tenant_id = $1 AND instance_id IN (SELECT instance_id FROM claimed)
                 AND id IN (SELECT id FROM vox_connectors.sync_runs WHERE tenant_id = $1 AND instance_id = $2
                            ORDER BY started_at DESC, id OFFSET 39)
             )
             SELECT EXISTS(SELECT FROM active_account) AS linked,
                    EXISTS(SELECT FROM active_account WHERE permitted) AS permitted,
                    EXISTS(SELECT FROM claimed) AS claimed",
                [tenant.into(), instance.into(), run.into(), import.is_some().into(), origin.to_owned().into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(vox_connections::StorageError::Backend)?;
        if !column::<bool>(&row, "linked")? {
            return Err(ConnectionError::NotFound);
        }
        if !column::<bool>(&row, "permitted")? {
            return Err(vox_connections::StorageError::Denied.into());
        }
        if !column::<bool>(&row, "claimed")? {
            return Err(ConnectionError::SyncRunning);
        }
        self.storage
            .activity
            .publish(tenant, Activity::ConnectorStatus);
        let service = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = service.finish_sync(tenant, instance, run, import).await {
                tracing::warn!(%error, "could not save connector sync result");
            }
        });
        Ok(())
    }

    async fn finish_sync(
        self: &Arc<Self>,
        tenant: Uuid,
        instance: Uuid,
        run: Uuid,
        import: Option<(super::Provider, String)>,
    ) -> Result<()> {
        let outcome = tokio::time::timeout(Duration::from_secs(460), async {
            match import {
                Some((provider, content)) => {
                    self.import_records(tenant, instance, provider, &content)
                        .await
                }
                None => self.sync_account(tenant, instance, Some(run)).await,
            }
        })
        .await;
        let (error, counts) = match outcome {
            Ok(Ok(report)) => (
                None,
                Some(
                    serde_json::to_value(SyncCounts::from(report))
                        .map_err(|_| vox_connections::StorageError::Backend)?,
                ),
            ),
            Ok(Err(ConnectionError::Provider(
                ProviderError::ReconnectRequired | ProviderError::AccountMismatch,
            ))) => (Some("reconnect_required"), None),
            Ok(Err(ConnectionError::Provider(ProviderError::RateLimited(_)))) => {
                (Some("rate_limited"), None)
            }
            Ok(Err(ConnectionError::Provider(ProviderError::HistoryGap))) => {
                (Some("history_gap"), None)
            }
            Ok(Err(ConnectionError::Provider(ProviderError::Authorization))) => {
                (Some("invalid_input"), None)
            }
            Ok(Err(ConnectionError::Provider(ProviderError::Request))) => {
                (Some("provider_request_failed"), None)
            }
            Ok(Err(ConnectionError::Provider(ProviderError::Response))) => {
                (Some("provider_invalid_response"), None)
            }
            Ok(Err(
                ConnectionError::Storage(_) | ConnectionError::Provider(ProviderError::Storage(_)),
            )) => (Some("storage_failed"), None),
            Ok(Err(ConnectionError::SyncPaused)) => (Some("paused"), None),
            Ok(Err(ConnectionError::Unavailable)) => (Some("provider_unavailable"), None),
            Ok(Err(_)) => (Some("sync_failed"), None),
            Err(_) => (Some("interrupted"), None),
        };
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "WITH completed AS (
                    UPDATE vox_connectors.accounts SET sync_run_id = NULL, sync_deadline = NULL,
                        sync_state = CASE WHEN $4::text IS NULL THEN 'succeeded'
                                          WHEN $4 = 'paused' THEN 'paused' ELSE 'failed' END,
                        sync_error = $4, sync_counts = COALESCE($5::jsonb, sync_counts),
                        last_synced_at = CASE WHEN $4::text IS NULL THEN now() ELSE last_synced_at END
                    WHERE tenant_id = $1 AND instance_id = $2 AND sync_run_id = $3
                    RETURNING instance_id,provider
                 ), recorded AS (
                    UPDATE vox_connectors.sync_runs SET finished_at = now(), error_code = $4,
                        counts = COALESCE($5::jsonb, steps->-1->'detail'->'counts')
                    WHERE tenant_id = $1 AND instance_id IN (SELECT instance_id FROM completed)
                      AND id = $3
                 )
                 SELECT EXISTS(SELECT FROM completed) AS updated,(SELECT provider FROM completed) AS provider",
                [
                    tenant.into(),
                    instance.into(),
                    run.into(),
                    error.map(str::to_owned).into(),
                    counts.into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(vox_connections::StorageError::Backend)?;
        if column::<bool>(&row, "updated")? {
            if error.is_none()
                && column::<Option<String>>(&row, "provider")?.as_deref() == Some("devrev")
            {
                self.schedule_devrev_tasks(tenant, instance);
            }
            self.storage
                .activity
                .publish(tenant, Activity::ConnectorStatus);
        }
        Ok(())
    }
}
