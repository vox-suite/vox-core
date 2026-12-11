use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use serde::Serialize;
use uuid::Uuid;
use vox_connections::providers::{
    Account, LinkedAccount, ProviderError, SyncReport, Tokens, github, steam, youtube,
};

use super::{ConnectedAccount, ConnectionError, ConnectionService, Provider, Result};
use crate::{backend, column, stmt};

#[derive(Serialize)]
pub struct GithubRepositories {
    repositories: Vec<github::Repository>,
    selected: Vec<String>,
}

impl ConnectionService {
    pub fn with_activity_providers(
        mut self,
        github: github::Client,
        steam: Option<(steam::Client, url::Url)>,
    ) -> Self {
        self.github = Some(github);
        self.steam = steam;
        self
    }

    pub(super) fn github(&self) -> Result<&github::Client> {
        self.github.as_ref().ok_or(ConnectionError::Unavailable)
    }

    pub(super) fn steam(&self) -> Result<(&steam::Client, &url::Url)> {
        self.steam
            .as_ref()
            .map(|(client, callback)| (client, callback))
            .ok_or(ConnectionError::Unavailable)
    }

    pub async fn link_github(&self, tenant: Uuid, pat: &str) -> Result<ConnectedAccount> {
        let linked = self.github()?.link(pat).await?;
        self.save_account(tenant, Provider::Github, linked, None)
            .await
    }

    pub async fn github_repositories(
        &self,
        tenant: Uuid,
        instance: Uuid,
    ) -> Result<GithubRepositories> {
        let (account, credentials) = self.credentials(tenant, instance, false).await?;
        if account.provider != Provider::Github {
            return Err(ConnectionError::NotFound);
        }
        let (selected, _, _) = self.github_selection(tenant, instance).await?;
        let repositories = self
            .github()?
            .repositories(&credentials.access_token)
            .await?;
        Ok(GithubRepositories {
            repositories,
            selected,
        })
    }

    pub async fn set_github_repositories(
        self: &Arc<Self>,
        tenant: Uuid,
        instance: Uuid,
        mut names: Vec<String>,
    ) -> Result<()> {
        names.sort_unstable();
        names.dedup();
        if !names.is_empty() {
            let allowed = self
                .github_repositories(tenant, instance)
                .await?
                .repositories;
            if names
                .iter()
                .any(|name| !allowed.iter().any(|repo| &repo.full_name == name))
            {
                return Err(ProviderError::Authorization.into());
            }
        }
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "UPDATE vox_connectors.accounts a
             SET github_repositories = $3,
                 github_synced_through = CASE WHEN a.github_repositories = $3
                     THEN a.github_synced_through ELSE NULL END,
                 github_branch_heads = CASE WHEN a.github_repositories = $3
                     THEN a.github_branch_heads ELSE '{}'::jsonb END
             FROM vox_storage.bindings b
             WHERE a.tenant_id = $1 AND a.instance_id = $2 AND a.provider = 'github'
               AND b.tenant_id = a.tenant_id AND b.instance_id = a.instance_id AND b.active
               AND (a.sync_state <> 'running' OR a.sync_deadline <= now())
             RETURNING a.instance_id",
                [tenant.into(), instance.into(), names.clone().into()],
            ))
            .await
            .map_err(backend)?;
        if row.is_none() {
            self.github_selection(tenant, instance).await?;
            return Err(ConnectionError::SyncRunning);
        }
        if !names.is_empty() {
            match self.start_sync(tenant, instance).await {
                Ok(()) | Err(ConnectionError::SyncRunning) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) async fn github_selection(
        &self,
        tenant: Uuid,
        instance: Uuid,
    ) -> Result<(Vec<String>, Option<DateTime<Utc>>, github::BranchHeads)> {
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "SELECT github_repositories,
                 CASE WHEN github_metadata_version = 2 THEN github_synced_through END AS github_synced_through,
                 CASE WHEN github_metadata_version = 2 THEN github_branch_heads ELSE '{}'::jsonb END AS github_branch_heads
             FROM vox_connectors.accounts a
             JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND a.instance_id = $2 AND a.provider = 'github' AND b.active",
                [tenant.into(), instance.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(ConnectionError::NotFound)?;
        Ok((
            column(&row, "github_repositories")?,
            column(&row, "github_synced_through")?,
            serde_json::from_value(column(&row, "github_branch_heads")?)
                .map_err(|_| vox_connections::StorageError::Backend)?,
        ))
    }

    pub(super) async fn save_github_heads(
        &self,
        tenant: Uuid,
        instance: Uuid,
        selected: Vec<String>,
        heads: github::BranchHeads,
    ) -> Result<()> {
        let heads =
            serde_json::to_value(heads).map_err(|_| vox_connections::StorageError::Backend)?;
        self.storage.admin.execute(stmt(
            "UPDATE vox_connectors.accounts SET github_branch_heads = $4, github_metadata_version = 2
             WHERE tenant_id = $1 AND instance_id = $2 AND provider = 'github' AND github_repositories = $3",
            [tenant.into(), instance.into(), selected.into(), heads.into()],
        )).await.map_err(backend)?;
        Ok(())
    }

    pub async fn start_import(
        self: &Arc<Self>,
        tenant: Uuid,
        provider: Provider,
        contents: String,
    ) -> Result<()> {
        let source = match provider {
            Provider::Youtube => "Google Takeout",
            _ => return Err(ConnectionError::NotFound),
        };
        if contents.trim().is_empty() || contents.len() > 24 * 1024 * 1024 {
            return Err(ProviderError::Authorization.into());
        }
        let account = self
            .save_account(
                tenant,
                provider,
                LinkedAccount {
                    account: Account {
                        id: "import".into(),
                        display_name: Some(source.into()),
                    },
                    tokens: Tokens {
                        access_token: String::new(),
                        refresh_token: String::new(),
                        expires_in: 0,
                        refresh_expires_in: None,
                    },
                },
                None,
            )
            .await?;
        self.start_job(tenant, account.instance_id, Some((provider, contents)))
            .await
    }

    pub(super) async fn import_records(
        &self,
        tenant: Uuid,
        instance: Uuid,
        provider: Provider,
        contents: &str,
    ) -> Result<SyncReport> {
        let storage = self.storage.open(tenant, instance).await?;
        Ok(match provider {
            Provider::Youtube => {
                provider
                    .spec()
                    .function::<youtube::ImportHistory>()?
                    .invoke(&storage, contents.as_bytes())
                    .await?
            }
            _ => return Err(ConnectionError::Unavailable),
        })
    }

    pub async fn poll_daily_connectors(self: Arc<Self>) {
        let availability = self.provider_availability();
        let providers: Vec<_> = [
            Provider::Github,
            Provider::Spotify,
            Provider::GoogleCalendar,
            Provider::DevRev,
        ]
        .into_iter()
        .filter(|provider| availability[provider.module()] == true)
        .map(|provider| provider.module().to_owned())
        .collect();
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let rows = self.storage.admin.query_all(stmt(
                "SELECT a.tenant_id, a.instance_id FROM vox_connectors.accounts a
                 JOIN vox_storage.bindings b USING (tenant_id, instance_id)
                 LEFT JOIN vox_connectors.module_contracts c ON c.tenant_id = a.tenant_id AND c.module = a.provider
                 WHERE a.provider = ANY($1) AND (a.provider <> 'github' OR cardinality(a.github_repositories) > 0)
                   AND b.active AND a.sync_error IS DISTINCT FROM 'reconnect_required'
                   AND COALESCE((c.contract->>'sync_to_database')::boolean, TRUE)
                   AND (a.sync_state <> 'running' OR a.sync_deadline <= now())
                   AND (a.last_attempt_at IS NULL OR a.last_attempt_at <= now() -
                       CASE WHEN a.sync_error = 'rate_limited' THEN interval '2 hours'
                            WHEN a.sync_state = 'failed' OR a.provider = 'spotify' THEN interval '15 minutes'
                            ELSE interval '1 day' END)
                 ORDER BY a.last_attempt_at NULLS FIRST LIMIT 8", [providers.clone().into()],
            )).await;
            match rows {
                Ok(rows) => {
                    for row in rows {
                        let (Ok(tenant), Ok(instance)) =
                            (column(&row, "tenant_id"), column(&row, "instance_id"))
                        else {
                            continue;
                        };
                        if let Err(error) = self.start_sync(tenant, instance).await {
                            tracing::debug!(%error, "Daily connector sync was not queued");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "Could not schedule daily connector sync"),
            }
        }
    }
}
