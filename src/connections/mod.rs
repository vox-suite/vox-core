mod credentials;
mod daily;
mod functions;
mod oauth_link;
mod sync_status;

pub use functions::{ConnectorContract, ConnectorFunction, FunctionOperation, ModelAccess};
pub use sync_status::AccountStatus;

use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, QueryResult, TransactionTrait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{
    StorageError,
    providers::{
        LinkedAccount, ProviderError, SyncReport, Tokens, devrev, github, google, playstation,
        spotify, steam, strava, youtube,
    },
};

use crate::{Grant, StorageHost, backend, column, stmt};
use credentials::Cipher;

#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[error("connector is unavailable")]
    Unavailable,
    #[error("Connector setup expired or was already consumed")]
    SetupExpired,
    #[error("connector account was not found")]
    NotFound,
    #[error("a sync is already running for this account")]
    SyncRunning,
    #[error("connector credentials could not be encrypted or decrypted")]
    Credentials,
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Storage(#[from] StorageError),
}

pub type Result<T> = std::result::Result<T, ConnectionError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Spotify,
    #[serde(rename = "playstation")]
    PlayStation,
    GoogleCalendar,
    Gmail,
    #[serde(rename = "devrev")]
    DevRev,
    Github,
    Steam,
    Youtube,
    Strava,
}

impl Provider {
    pub fn module(self) -> &'static str {
        match self {
            Self::Spotify => spotify::MODULE,
            Self::PlayStation => playstation::MODULE,
            Self::GoogleCalendar => "google_calendar",
            Self::Gmail => "gmail",
            Self::DevRev => devrev::MODULE,
            Self::Github => github::MODULE,
            Self::Steam => steam::MODULE,
            Self::Youtube => youtube::MODULE,
            Self::Strava => strava::MODULE,
        }
    }

    pub const ALL: [Self; 9] = [
        Self::Spotify,
        Self::PlayStation,
        Self::GoogleCalendar,
        Self::Gmail,
        Self::DevRev,
        Self::Github,
        Self::Steam,
        Self::Youtube,
        Self::Strava,
    ];

    pub(crate) fn module_spec(self) -> vox_connections::ModuleSpec {
        match self {
            Self::Spotify => spotify::module_spec(),
            Self::PlayStation => playstation::module_spec(),
            Self::GoogleCalendar => google::Kind::Calendar.module_spec(),
            Self::Gmail => google::Kind::Gmail.module_spec(),
            Self::DevRev => devrev::module_spec(),
            Self::Github => github::module_spec(),
            Self::Steam => steam::module_spec(),
            Self::Youtube => youtube::module_spec(),
            Self::Strava => strava::module_spec(),
        }
    }

    fn google_kind(self) -> Result<google::Kind> {
        match self {
            Self::GoogleCalendar => Ok(google::Kind::Calendar),
            Self::Gmail => Ok(google::Kind::Gmail),
            _ => Err(ConnectionError::Unavailable),
        }
    }

    fn from_row(row: &QueryResult) -> Result<Self> {
        Self::for_module(&column::<String>(row, "provider")?)
            .ok_or_else(|| StorageError::Backend.into())
    }

    pub(crate) fn for_module(module: &str) -> Option<Self> {
        Some(match module {
            spotify::MODULE => Self::Spotify,
            playstation::MODULE => Self::PlayStation,
            "google_calendar" => Self::GoogleCalendar,
            "gmail" => Self::Gmail,
            devrev::MODULE => Self::DevRev,
            github::MODULE => Self::Github,
            steam::MODULE => Self::Steam,
            youtube::MODULE => Self::Youtube,
            strava::MODULE => Self::Strava,
            _ => return None,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct OAuthLink {
    pub id: Uuid,
    pub url: String,
}

#[derive(Debug, Serialize)]
pub struct ConnectedAccount {
    pub instance_id: Uuid,
    pub provider: Provider,
    pub account_id: String,
    pub display_name: Option<String>,
}

impl ConnectedAccount {
    fn from_row(row: &QueryResult) -> Result<Self> {
        Ok(Self {
            instance_id: column(row, "instance_id")?,
            provider: Provider::from_row(row)?,
            account_id: column(row, "account_id")?,
            display_name: column(row, "display_name")?,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Credentials {
    access_token: String,
    refresh_token: String,
    access_expires_at: DateTime<Utc>,
    refresh_expires_at: Option<DateTime<Utc>>,
}

impl Credentials {
    fn from_tokens(tokens: Tokens) -> Result<Self> {
        let now = Utc::now();
        let expiry = |seconds: u64| {
            i64::try_from(seconds)
                .ok()
                .and_then(TimeDelta::try_seconds)
                .and_then(|duration| now.checked_add_signed(duration))
                .ok_or(ProviderError::Response)
        };
        Ok(Self {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            access_expires_at: expiry(tokens.expires_in)?,
            refresh_expires_at: tokens.refresh_expires_in.map(expiry).transpose()?,
        })
    }
}

/// The host supplies an authenticated tenant and keeps the encryption key outside Postgres.
pub struct ConnectionService {
    storage: StorageHost,
    cipher: Cipher,
    spotify: Option<spotify::Client>,
    playstation: Option<playstation::Client>,
    google: Option<(google::Client, url::Url)>,
    gmail_enabled: bool,
    devrev: Option<devrev::Client>,
    github: Option<github::Client>,
    steam: Option<(steam::Client, url::Url)>,
}

impl ConnectionService {
    pub fn timeline(&self) -> crate::timeline::Timeline<'_> {
        crate::timeline::Timeline::new(&self.storage)
    }

    pub async fn timeline_instance(&self, tenant: Uuid) -> Result<Uuid> {
        Ok(self.timeline().instance_id(tenant).await?)
    }

    pub fn module_links(&self) -> crate::module_links::ModuleLinks<'_> {
        crate::module_links::ModuleLinks(&self.storage)
    }

    pub async fn poll_module_links(self: std::sync::Arc<Self>) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
        loop {
            interval.tick().await;
            if let Err(error) = self.module_links().deliver().await {
                tracing::warn!(?error, "Module projection worker could not process changes");
            }
        }
    }

    pub async fn ready(&self) -> Result<()> {
        self.storage
            .admin
            .execute(stmt("SELECT 1 FROM vox_connectors.accounts LIMIT 0", []))
            .await
            .map_err(backend)?;
        self.storage
            .runtime
            .execute(stmt("SELECT 1", []))
            .await
            .map_err(backend)?;
        Ok(())
    }

    pub fn new(
        storage: StorageHost,
        key: &[u8; 32],
        spotify: Option<spotify::Client>,
        playstation: Option<playstation::Client>,
    ) -> Result<Self> {
        Ok(Self {
            storage,
            cipher: Cipher::new(key)?,
            spotify,
            playstation,
            google: None,
            gmail_enabled: false,
            devrev: None,
            github: None,
            steam: None,
        })
    }

    pub fn with_more_providers(
        mut self,
        google: Option<(google::Client, url::Url)>,
        gmail_enabled: bool,
        devrev: Option<devrev::Client>,
    ) -> Self {
        self.google = google;
        self.gmail_enabled = gmail_enabled;
        self.devrev = devrev;
        self
    }

    fn google(&self, provider: Provider) -> Result<(&google::Client, &url::Url)> {
        provider.google_kind()?;
        if provider == Provider::Gmail && !self.gmail_enabled {
            return Err(ConnectionError::Unavailable);
        }
        self.google
            .as_ref()
            .map(|(client, redirect)| (client, redirect))
            .ok_or(ConnectionError::Unavailable)
    }

    fn devrev(&self) -> Result<&devrev::Client> {
        self.devrev.as_ref().ok_or(ConnectionError::Unavailable)
    }

    pub async fn link_devrev(&self, tenant: Uuid, pat: &str) -> Result<ConnectedAccount> {
        let linked = self.devrev()?.link(pat).await?;
        self.save_account(tenant, Provider::DevRev, linked, None)
            .await
    }

    pub async fn link_playstation(&self, tenant: Uuid, npsso: &str) -> Result<ConnectedAccount> {
        let linked = self.playstation()?.link(npsso).await?;
        self.save_account(tenant, Provider::PlayStation, linked, None)
            .await
    }

    pub async fn list_accounts(&self, tenant: Uuid) -> Result<Vec<ConnectedAccount>> {
        let rows = self.storage.admin.query_all(stmt(
            "SELECT a.instance_id, a.provider, a.account_id, a.display_name
             FROM vox_connectors.accounts a JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND b.active ORDER BY a.provider, a.account_id",
            [tenant.into()],
        )).await.map_err(backend)?;
        rows.iter().map(ConnectedAccount::from_row).collect()
    }

    /// Rotate credentials on demand. Sync also refreshes an expiring access token.
    pub async fn refresh(&self, tenant: Uuid, instance: Uuid) -> Result<()> {
        self.credentials(tenant, instance, true).await?;
        Ok(())
    }

    pub async fn sync(&self, tenant: Uuid, instance: Uuid) -> Result<SyncReport> {
        let (account, credentials) = self.credentials(tenant, instance, false).await?;
        let storage = self.storage.open(tenant, instance).await?;
        let report = match account.provider {
            Provider::Spotify => {
                self.spotify()?
                    .sync(&storage, &account.account_id, &credentials.access_token)
                    .await?
            }
            Provider::PlayStation => {
                self.playstation()?
                    .sync(&storage, &account.account_id, &credentials.access_token)
                    .await?
            }
            Provider::GoogleCalendar | Provider::Gmail => {
                self.google(account.provider)?
                    .0
                    .sync(
                        account.provider.google_kind()?,
                        &storage,
                        &account.account_id,
                        &credentials.access_token,
                    )
                    .await?
            }
            Provider::DevRev => {
                self.devrev()?
                    .sync(&storage, &account.account_id, &credentials.access_token)
                    .await?
            }
            Provider::Github => {
                let (selected, since, mut heads) = self.github_selection(tenant, instance).await?;
                let report = self
                    .github()?
                    .sync(
                        &storage,
                        &account.account_id,
                        &credentials.access_token,
                        &selected,
                        since,
                        &mut heads,
                    )
                    .await?;
                self.save_github_heads(tenant, instance, selected, heads)
                    .await?;
                report
            }
            Provider::Steam => self.steam()?.0.sync(&storage, &account.account_id).await?,
            Provider::Youtube | Provider::Strava => return Err(ProviderError::Authorization.into()),
        };
        Ok(report)
    }

    fn spotify(&self) -> Result<&spotify::Client> {
        self.spotify.as_ref().ok_or(ConnectionError::Unavailable)
    }

    fn playstation(&self) -> Result<&playstation::Client> {
        self.playstation
            .as_ref()
            .ok_or(ConnectionError::Unavailable)
    }

    async fn save_account(
        &self,
        tenant: Uuid,
        provider: Provider,
        linked: LinkedAccount,
        oauth_setup: Option<Uuid>,
    ) -> Result<ConnectedAccount> {
        let credentials = Credentials::from_tokens(linked.tokens)?;
        let spec = crate::modules::spec(provider.module()).ok_or(ConnectionError::Unavailable)?;
        self.storage.provision(&spec.manifest()).await?;
        let grants: Vec<Grant> = spec.storage.iter().map(Grant::from_access).collect();

        let tx = self.storage.admin.begin().await.map_err(backend)?;
        let account_id = linked.account.id;
        // A row lock alone cannot serialize the first link, when the account row is absent.
        tx.execute(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [format!(
                "vox-connectors/link/{tenant}/{}/{account_id}",
                provider.module()
            )
            .into()],
        ))
        .await
        .map_err(backend)?;
        let prior = tx.query_one(stmt(
            "SELECT a.instance_id, b.active
             FROM vox_connectors.accounts a JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND a.provider = $2 AND a.account_id = $3
             FOR UPDATE OF a FOR SHARE OF b",
            [tenant.into(), provider.module().into(), account_id.clone().into()],
        )).await.map_err(backend)?;

        let instance = match prior.as_ref() {
            Some(row) if column::<bool>(row, "active")? => column(row, "instance_id")?,
            _ => self
                .storage
                .grant_in(&tx, tenant, provider.module(), &grants)
                .await?
                .instance_id(),
        };
        let ciphertext = self
            .cipher
            .seal(&account_context(tenant, instance, provider), &credentials)?;
        let display_name = linked.account.display_name;
        tx.execute(stmt(
            "INSERT INTO vox_connectors.accounts AS current_account (instance_id, tenant_id, provider, account_id, display_name, credentials)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (tenant_id, provider, account_id) DO UPDATE
             SET instance_id = EXCLUDED.instance_id, display_name = EXCLUDED.display_name, credentials = EXCLUDED.credentials,
                 sync_state = CASE WHEN current_account.sync_error = 'reconnect_required'
                     THEN CASE WHEN current_account.last_synced_at IS NULL THEN 'never' ELSE 'succeeded' END
                     ELSE current_account.sync_state END,
                 sync_error = NULLIF(current_account.sync_error, 'reconnect_required')",
            [
                instance.into(), tenant.into(), provider.module().into(), account_id.clone().into(),
                display_name.clone().into(), ciphertext.into(),
            ],
        )).await.map_err(backend)?;
        if let Some(setup) = oauth_setup {
            tx.execute(stmt(
                "UPDATE vox_connectors.spotify_links SET status = 'authorized', authorization_ciphertext = NULL
                 WHERE tenant_id = $1 AND id = $2 AND provider = $3 AND status = 'exchanging'",
                [tenant.into(), setup.into(), provider.module().into()],
            )).await.map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok(ConnectedAccount {
            instance_id: instance,
            provider,
            account_id,
            display_name,
        })
    }

    async fn credentials(
        &self,
        tenant: Uuid,
        instance: Uuid,
        force: bool,
    ) -> Result<(ConnectedAccount, Credentials)> {
        // Keep refreshes serialized so a rotation cannot consume the same refresh token twice.
        let tx = self.storage.admin.begin().await.map_err(backend)?;
        let row = tx.query_one(stmt(
            "SELECT a.instance_id, a.provider, a.account_id, a.display_name, a.credentials
             FROM vox_connectors.accounts a JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND a.instance_id = $2 AND b.active
             FOR UPDATE OF a FOR SHARE OF b",
            [tenant.into(), instance.into()],
        )).await.map_err(backend)?.ok_or(ConnectionError::NotFound)?;
        let account = ConnectedAccount::from_row(&row)?;
        let context = account_context(tenant, instance, account.provider);
        let mut credentials: Credentials =
            self.cipher.open(&context, column(&row, "credentials")?)?;
        let now = Utc::now();
        if matches!(
            account.provider,
            Provider::Spotify | Provider::PlayStation | Provider::GoogleCalendar | Provider::Gmail
        ) && (force || credentials.access_expires_at <= now + TimeDelta::seconds(60))
        {
            if credentials
                .refresh_expires_at
                .is_some_and(|expiry| expiry <= now)
            {
                return Err(ProviderError::ReconnectRequired.into());
            }
            let refreshed = match account.provider {
                Provider::Spotify => self.spotify()?.refresh(&credentials.refresh_token).await?,
                Provider::PlayStation => {
                    self.playstation()?
                        .refresh(&credentials.refresh_token)
                        .await?
                }
                Provider::GoogleCalendar | Provider::Gmail => {
                    self.google(account.provider)?
                        .0
                        .refresh(account.provider.google_kind()?, &credentials.refresh_token)
                        .await?
                }
                _ => return Err(ProviderError::ReconnectRequired.into()),
            };
            credentials = Credentials::from_tokens(refreshed)?;
            let ciphertext = self.cipher.seal(&context, &credentials)?;
            tx.execute(stmt(
                "UPDATE vox_connectors.accounts SET credentials = $3 WHERE tenant_id = $1 AND instance_id = $2",
                [tenant.into(), instance.into(), ciphertext.into()],
            )).await.map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok((account, credentials))
    }
}

fn account_context(tenant: Uuid, instance: Uuid, provider: Provider) -> String {
    format!(
        "vox-connectors/account/v1/{tenant}/{instance}/{}",
        provider.module()
    )
}

pub(crate) fn connector_event(
    module: &str,
    resource: &str,
    export: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    let provider = Provider::for_module(module)?;
    provider
        .functions()
        .into_iter()
        .find(|function| {
            function.operation == FunctionOperation::Emit
                && function.resource == Some(resource)
                && export.is_none_or(|export| function.event_export == Some(export))
        })
        .map(|function| (provider.module(), function.id))
}
