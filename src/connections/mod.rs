pub mod actions;
pub mod agent_identity;
pub mod blueprint_connectors;
pub mod blueprints;
mod contract;
mod credentials;
mod daily;
pub mod desktop_voice;
mod dispatch;
mod effort;
pub mod fold;
mod functions;
pub mod meeting_access;
pub mod memory;
mod oauth_link;
mod page_checkpoint;
pub mod playstation_history;
pub(crate) mod playstation_import;
pub mod playstation_login;
mod spotify_history;
mod sync;
mod sync_history;
mod sync_status;
mod task_updates;

pub use contract::ConnectorContract;
pub use sync_status::AccountStatus;
pub use vox_connections::{ConnectorFunction, FunctionOperation, ModelAccess};

use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, QueryResult, TransactionTrait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{
    StorageError,
    providers::{
        LinkedAccount, ProviderError, Tokens, devrev, github, google, playstation, spotify, steam,
        youtube,
    },
};

use crate::{StorageHost, backend, column, module_links::LinkRequest, stmt};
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
    #[error("sync paused with a saved checkpoint")]
    SyncPaused,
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
}

impl Provider {
    pub(crate) fn spec(self) -> &'static vox_connections::ModuleSpec {
        crate::modules::spec(self.module()).expect("registered provider must have a module spec")
    }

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
        }
    }

    pub const ALL: [Self; 8] = [
        Self::Spotify,
        Self::PlayStation,
        Self::GoogleCalendar,
        Self::Gmail,
        Self::DevRev,
        Self::Github,
        Self::Steam,
        Self::Youtube,
    ];

    pub(crate) fn module_spec(self) -> vox_connections::ModuleSpec {
        match self {
            Self::Spotify => spotify::module_spec(),
            Self::PlayStation => playstation_import::spec(),
            Self::GoogleCalendar => google::Kind::Calendar.module_spec(),
            Self::Gmail => google::Kind::Gmail.module_spec(),
            Self::DevRev => task_updates::spec(),
            Self::Github => github::module_spec(),
            Self::Steam => steam::module_spec(),
            Self::Youtube => youtube::module_spec(),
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
    #[serde(default)]
    calendar_write: bool,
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
            calendar_write: false,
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
    memory_key: ring::hmac::Key,
    memory_enabled: bool,
    memory_chat: bool,
    memory_voice: bool,
    memory_pilot: Option<memory::pilot::Pilot>,
    kram: Option<crate::kram::Sealer>,
    spotify: Option<spotify::Client>,
    playstation: Option<playstation::Client>,
    google: Option<(google::Client, url::Url)>,
    gmail_enabled: bool,
    task_agent: Option<Arc<crate::agent::Agent>>,
    estimating: std::sync::Mutex<std::collections::HashSet<Uuid>>,
    devrev: Option<devrev::Client>,
    github: Option<github::Client>,
    steam: Option<(steam::Client, url::Url)>,
}

impl ConnectionService {
    pub fn with_kram_key(mut self, public: &str, key: &[u8; 32]) -> Result<Self> {
        self.kram = Some(crate::kram::Sealer::new(public, key)?);
        Ok(self)
    }

    pub fn kram_enabled(&self) -> bool {
        self.kram.is_some()
    }

    pub async fn record_kram(
        &self,
        tenant: Uuid,
        input: crate::kram::Entry,
    ) -> vox_connections::Result<()> {
        crate::kram::record(
            &self.storage,
            self.kram.as_ref().ok_or(StorageError::Backend)?,
            tenant,
            input,
        )
        .await
    }

    pub fn tasks(&self) -> crate::tasks::Tasks<'_> {
        crate::tasks::Tasks::from_host(&self.storage)
    }
    pub fn finance(&self) -> crate::finance::Finance<'_> {
        crate::finance::Finance(&self.storage)
    }

    pub fn meetings(&self) -> crate::meetings::Meetings<'_> {
        crate::meetings::Meetings(&self.storage)
    }

    pub async fn meeting_excerpt(
        &self,
        tenant: Uuid,
        id: Option<Uuid>,
        view: meeting_access::MeetingView,
    ) -> Result<crate::meetings::Excerpt> {
        let spec = crate::modules::spec(crate::meetings::MODULE).ok_or(StorageError::NotFound)?;
        match view {
            meeting_access::MeetingView::Summary => {
                spec.function::<crate::meetings::ReadSummary>()?
                    .read(self, tenant, id)
                    .await
            }
            meeting_access::MeetingView::Transcript => {
                spec.function::<crate::meetings::ReadTranscript>()?
                    .read(self, tenant, id)
                    .await
            }
        }
    }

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
            memory_key: memory::receipt_key(key),
            memory_enabled: false,
            memory_chat: false,
            memory_voice: false,
            memory_pilot: None,
            kram: None,
            spotify,
            playstation,
            google: None,
            gmail_enabled: false,
            devrev: None,
            task_agent: None,
            estimating: Default::default(),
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

    pub async fn link_playstation(
        self: &Arc<Self>,
        tenant: Uuid,
        npsso: &str,
    ) -> Result<ConnectedAccount> {
        let linked = self.playstation()?.link(npsso).await?;
        let account = self
            .save_account(tenant, Provider::PlayStation, linked, None)
            .await?;
        self.module_links()
            .create(
                tenant,
                LinkRequest::playstation_timeline(account.instance_id, playstation_history::EXPORT),
            )
            .await?;
        if let Err(error) = self.start_sync(tenant, account.instance_id).await {
            tracing::debug!(%error, "PlayStation initial sync was not queued");
        }
        Ok(account)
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
        self.save_authorized_account(tenant, provider, linked, oauth_setup, None)
            .await
    }
    async fn save_authorized_account(
        &self,
        tenant: Uuid,
        provider: Provider,
        linked: LinkedAccount,
        oauth_setup: Option<Uuid>,
        write_instance: Option<Uuid>,
    ) -> Result<ConnectedAccount> {
        let mut credentials = Credentials::from_tokens(linked.tokens)?;
        credentials.calendar_write = write_instance.is_some();
        let spec = crate::modules::spec(provider.module()).ok_or(ConnectionError::Unavailable)?;
        self.storage.provision(&spec.manifest()).await?;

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

        if let Some(expected) = write_instance {
            if provider != Provider::GoogleCalendar
                || !prior.as_ref().is_some_and(|r| {
                    column::<bool>(r, "active").ok() == Some(true)
                        && column::<Uuid>(r, "instance_id").ok() == Some(expected)
                })
            {
                return Err(ProviderError::AccountMismatch.into());
            }
        }
        let instance = match prior.as_ref() {
            Some(row) if column::<bool>(row, "active")? => column(row, "instance_id")?,
            _ => self
                .storage
                .grant_installed_module_in(&tx, tenant, provider.module())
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
             SET page_checkpoint = CASE WHEN current_account.instance_id = EXCLUDED.instance_id
                     THEN current_account.page_checkpoint END,
                 spotify_history_checkpoint = CASE WHEN current_account.instance_id = EXCLUDED.instance_id
                     THEN current_account.spotify_history_checkpoint END,
                 instance_id = EXCLUDED.instance_id, display_name = EXCLUDED.display_name, credentials = EXCLUDED.credentials,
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
        self.account_credentials(tenant, instance, force, false)
            .await
    }

    async fn account_credentials(
        &self,
        tenant: Uuid,
        instance: Uuid,
        force: bool,
        disable_calendar: bool,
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
        let refresh = matches!(
            account.provider,
            Provider::Spotify | Provider::PlayStation | Provider::GoogleCalendar | Provider::Gmail
        ) && (force || credentials.access_expires_at <= now + TimeDelta::seconds(60));
        if disable_calendar {
            if account.provider != Provider::GoogleCalendar {
                return Err(StorageError::Denied.into());
            }
            credentials.calendar_write = false;
        } else if refresh {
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
            let write = credentials.calendar_write;
            credentials = Credentials::from_tokens(refreshed)?;
            credentials.calendar_write = write;
        }
        if disable_calendar || refresh {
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
    if module == crate::finance::MODULE
        && resource == crate::finance::RESOURCE
        && export.is_none_or(|id| id == "activity")
    {
        use vox_connections::ModuleFunction;
        return Some((crate::finance::MODULE, crate::finance::Emit::FUNCTION.id));
    }
    if module == crate::meetings::MODULE
        && resource == crate::meetings::RESOURCE
        && export.is_none_or(|export| export == crate::meetings::ACTIVITY_EXPORT)
    {
        use vox_connections::ModuleFunction;
        return Some((
            crate::meetings::MODULE,
            crate::meetings::EmitMeeting::FUNCTION.id,
        ));
    }
    if module == playstation::MODULE
        && resource == playstation_import::RESOURCE
        && export.is_none_or(|export| export == playstation_import::EXPORT)
    {
        use vox_connections::ModuleFunction;
        return Some((
            playstation::MODULE,
            playstation_import::EmitGameplay::FUNCTION.id,
        ));
    }
    if module == playstation::MODULE
        && resource == playstation_history::RESOURCE
        && export.is_none_or(|export| export == playstation_history::EXPORT)
    {
        use vox_connections::ModuleFunction;
        return Some((
            playstation::MODULE,
            playstation_history::EmitPlaytime::FUNCTION.id,
        ));
    }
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
