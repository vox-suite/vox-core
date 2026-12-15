use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use serde::Serialize;
use uuid::Uuid;
use vox_connections::providers::{
    Account, LinkedAccount, ProviderError, SyncReport, Tokens, github, steam, youtube,
};

use super::playstation_import::{self, ImportGameplay};
use super::{ConnectedAccount, ConnectionError, ConnectionService, Provider, Result};
use crate::{backend, column, module_links::LinkRequest, stmt};

// Expired running jobs use the same retry interval as recorded failures.
const DUE_ACCOUNTS: &str = "SELECT a.tenant_id, a.instance_id FROM vox_connectors.accounts a
                 JOIN vox_storage.bindings b USING (tenant_id, instance_id)
                 LEFT JOIN vox_connectors.module_contracts c ON c.tenant_id = a.tenant_id AND c.module = a.provider
                 WHERE a.provider = ANY($1) AND (a.provider <> 'github' OR cardinality(a.github_repositories) > 0)
                   AND (a.provider <> 'playstation' OR a.account_id <> 'import')
                   AND b.active AND a.sync_error IS DISTINCT FROM 'reconnect_required'
                   AND COALESCE((c.contract->>'sync_to_database')::boolean, TRUE)
                   AND (a.sync_state <> 'running' OR a.sync_deadline <= now())
                   AND (a.last_attempt_at IS NULL OR a.last_attempt_at <= now() -
                       CASE WHEN a.sync_error = 'rate_limited' THEN interval '2 hours'
                            WHEN a.sync_state = 'paused' THEN interval '1 minute'
                            WHEN a.sync_state IN ('failed', 'running') OR a.provider = 'spotify' THEN interval '15 minutes'
                            WHEN a.provider = 'playstation' THEN interval '30 minutes'
                            ELSE interval '1 day' END)
                 ORDER BY a.last_attempt_at NULLS FIRST LIMIT 8";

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
        let (selected, _) = self.github_selection(tenant, instance).await?;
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
                 page_checkpoint = CASE WHEN a.github_repositories = $3 THEN a.page_checkpoint END,
                 github_synced_through = CASE WHEN a.github_repositories = $3
                     THEN a.github_synced_through ELSE NULL END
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
    ) -> Result<(Vec<String>, Option<DateTime<Utc>>)> {
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "SELECT github_repositories,
                 CASE WHEN github_metadata_version = 2 THEN github_synced_through END AS github_synced_through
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
        ))
    }

    pub(super) async fn save_github_progress(
        &self,
        pages: &super::page_checkpoint::PageCheckpoint<'_>,
        selected: Vec<String>,
        progress: github::RepositorySync,
    ) -> Result<vox_connections::providers::SyncReport> {
        if serde_json::to_value(&progress).map_err(|_| vox_connections::StorageError::Backend)?["_yielded"]
            == true
        {
            return Err(ConnectionError::SyncPaused);
        }
        let updated = self.storage.admin.execute(stmt(
            "UPDATE vox_connectors.accounts a
             SET github_metadata_version = 2,
                 github_synced_through = $4::timestamptz - interval '2 minutes', page_checkpoint = NULL
             FROM vox_storage.bindings b
             WHERE a.tenant_id = $1 AND a.instance_id = $2 AND a.provider = 'github'
               AND a.github_repositories = $3 AND a.sync_run_id IS NOT DISTINCT FROM $5::uuid
               AND (b.tenant_id, b.instance_id) = (a.tenant_id, a.instance_id) AND b.active",
            [
                pages.tenant.into(),
                pages.account.instance_id.into(),
                selected.into(),
                progress.started_at.into(),
                pages.run.into(),
            ],
        )).await.map_err(backend)?;
        if updated.rows_affected() == 0 {
            return Err(vox_connections::StorageError::StaleSync.into());
        }
        Ok(progress.report)
    }

    pub async fn start_import(
        self: &Arc<Self>,
        tenant: Uuid,
        provider: Provider,
        contents: String,
    ) -> Result<()> {
        let source = match provider {
            Provider::Youtube => "Google Takeout",
            Provider::PlayStation => "Sony data export",
            _ => return Err(ConnectionError::NotFound),
        };
        if contents.trim().is_empty() || contents.len() > 24 * 1024 * 1024 {
            return Err(ProviderError::Authorization.into());
        }
        if provider == Provider::PlayStation {
            playstation_import::parse(&contents)?;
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
        if provider == Provider::PlayStation {
            self.module_links()
                .create(
                    tenant,
                    LinkRequest::playstation_timeline(
                        account.instance_id,
                        playstation_import::EXPORT,
                    ),
                )
                .await?;
        }
        self.start_job(
            tenant,
            account.instance_id,
            Some((provider, contents)),
            "import",
        )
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
            Provider::PlayStation => {
                provider
                    .spec()
                    .function::<ImportGameplay>()?
                    .invoke(&storage, playstation_import::parse(contents)?)
                    .await?
            }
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
            Provider::PlayStation,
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
            let rows = self
                .storage
                .admin
                .query_all(stmt(DUE_ACCOUNTS, [providers.clone().into()]))
                .await;
            match rows {
                Ok(rows) => {
                    for row in rows {
                        let (Ok(tenant), Ok(instance)) =
                            (column(&row, "tenant_id"), column(&row, "instance_id"))
                        else {
                            continue;
                        };
                        if let Err(error) =
                            self.start_job(tenant, instance, None, "scheduled").await
                        {
                            tracing::debug!(%error, "Daily connector sync was not queued");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "Could not schedule daily connector sync"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::TransactionTrait;

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn schedules_playstation_accounts_only_when_a_live_sync_is_due() {
        let storage = crate::StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        let tx = storage.admin.begin().await.unwrap();
        let tenant = Uuid::new_v4();
        let due = Uuid::new_v4();
        for (instance, account, minutes, sync_error) in [
            (due, "123", 31, None),
            (Uuid::new_v4(), "456", 29, None),
            (Uuid::new_v4(), "import", 90, None),
            (Uuid::new_v4(), "789", 90, Some("reconnect_required")),
            (Uuid::new_v4(), "012", 90, Some("rate_limited")),
        ] {
            tx.execute(stmt(
                "INSERT INTO vox_storage.bindings(instance_id, tenant_id, module, grants)
                 VALUES ($1,$2,'playstation','[]')",
                [instance.into(), tenant.into()],
            ))
            .await
            .unwrap();
            tx.execute(stmt(
                "INSERT INTO vox_connectors.accounts(instance_id, tenant_id, provider, account_id,
                    credentials, sync_state, last_attempt_at, sync_error)
                 VALUES ($1,$2,'playstation',$3,''::bytea,'succeeded',
                    now()-make_interval(mins => $4),$5)",
                [
                    instance.into(),
                    tenant.into(),
                    account.into(),
                    minutes.into(),
                    sync_error.into(),
                ],
            ))
            .await
            .unwrap();
        }
        let rows = tx
            .query_all(stmt(DUE_ACCOUNTS, [vec!["playstation".to_owned()].into()]))
            .await
            .unwrap();
        let selected: Vec<_> = rows
            .iter()
            .filter(|row| column::<Uuid>(row, "tenant_id").unwrap() == tenant)
            .map(|row| column::<Uuid>(row, "instance_id").unwrap())
            .collect();
        assert_eq!(selected, [due]);
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn scheduler_retries_expired_sync_without_claiming_a_live_lease() {
        let storage = crate::StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        let tx = storage.admin.begin().await.unwrap();
        let tenant = Uuid::new_v4();
        let expired = Uuid::new_v4();
        let live = Uuid::new_v4();
        for (instance, lease_offset) in [(expired, -2), (live, 2)] {
            tx.execute(stmt(
                "INSERT INTO vox_storage.bindings(instance_id, tenant_id, module, grants)
                 VALUES ($1,$2,'github','[]')",
                [instance.into(), tenant.into()],
            ))
            .await
            .unwrap();
            tx.execute(stmt(
                "INSERT INTO vox_connectors.accounts(instance_id,tenant_id,provider,account_id,
                    credentials, github_repositories, sync_state, sync_run_id, last_attempt_at, sync_deadline)
                 VALUES ($1,$2,'github',$3,''::bytea,ARRAY['sample/repo'],'running',$4,
                    now()-interval '16 minutes',now()+make_interval(mins => $5))",
                [instance.into(), tenant.into(), instance.to_string().into(), Uuid::new_v4().into(), lease_offset.into()],
            ))
            .await
            .unwrap();
        }
        let due = tx
            .query_all(stmt(DUE_ACCOUNTS, [vec!["github".to_owned()].into()]))
            .await
            .unwrap();
        let matches = |id: Uuid| {
            due.iter()
                .any(|row| column::<Uuid>(row, "instance_id").ok() == Some(id))
        };
        assert!(matches(expired));
        assert!(!matches(live));
        tx.rollback().await.unwrap();
    }
}
