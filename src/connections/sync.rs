use uuid::Uuid;
use vox_connections::providers::{
    ProviderError, SyncReport, devrev, github, google, playstation, spotify, steam,
};

use super::{
    ConnectedAccount, ConnectionService, Provider, Result, page_checkpoint::PageCheckpoint,
    spotify_history::Checkpoints,
};
use crate::ScopedStorage;

impl ConnectionService {
    pub async fn sync(&self, tenant: Uuid, instance: Uuid) -> Result<SyncReport> {
        self.sync_account(tenant, instance, None).await
    }

    pub(super) async fn sync_account(
        &self,
        tenant: Uuid,
        instance: Uuid,
        run: Option<Uuid>,
    ) -> Result<SyncReport> {
        let (account, credentials) = self.credentials(tenant, instance, false).await?;
        let store = self.storage.open(tenant, instance).await?;
        let provider = account.provider;
        let spec = provider.spec();
        let id = &account.account_id;
        let token = &credentials.access_token;
        let pages = PageCheckpoint {
            db: &self.storage.admin,
            tenant,
            account: &account,
            run,
        };
        Ok(match provider {
            Provider::Spotify => {
                spec.function::<spotify::SyncSongsPlayed>()?
                    .invoke(
                        self.spotify()?,
                        &store,
                        id,
                        token,
                        &Checkpoints::new(self, tenant, instance),
                    )
                    .await?
            }
            Provider::PlayStation => {
                spec.function::<playstation::SyncGames>()?
                    .invoke(self.playstation()?, &store, id, token, &pages)
                    .await?
            }
            Provider::GoogleCalendar => {
                spec.function::<google::SyncCalendar>()?
                    .invoke(self.google(provider)?.0, &store, id, token, &pages)
                    .await?
            }
            Provider::Gmail => {
                spec.function::<google::SyncInbox>()?
                    .invoke(self.google(provider)?.0, &store, id, token, &pages)
                    .await?
            }
            Provider::DevRev => {
                spec.function::<devrev::SyncWork>()?
                    .invoke(self.devrev()?, &store, id, token)
                    .await?
            }
            Provider::Github => self.sync_github(tenant, &account, &store, token).await?,
            Provider::Steam => {
                spec.function::<steam::SyncPlaytime>()?
                    .invoke(self.steam()?.0, &store, id)
                    .await?
            }
            Provider::Youtube => return Err(ProviderError::Authorization.into()),
        })
    }

    async fn sync_github(
        &self,
        tenant: Uuid,
        account: &ConnectedAccount,
        store: &ScopedStorage,
        token: &str,
    ) -> Result<SyncReport> {
        let instance = account.instance_id;
        let (selected, since, mut heads) = self.github_selection(tenant, instance).await?;
        let report = account
            .provider
            .spec()
            .function::<github::SyncRepositories>()?
            .invoke(
                self.github()?,
                store,
                &account.account_id,
                token,
                github::RepositorySelection {
                    repositories: &selected,
                    since,
                    branch_heads: &mut heads,
                },
            )
            .await?;
        self.save_github_heads(tenant, instance, selected, heads)
            .await?;
        Ok(report)
    }
}
