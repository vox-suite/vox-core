mod credentials;

use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, QueryResult, TransactionTrait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{
    StorageError,
    providers::{LinkedAccount, ProviderError, SyncReport, Tokens, playstation, spotify},
};

use crate::{Grant, StorageHost, backend, column, stmt};
use credentials::Cipher;

#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[error("connector is unavailable")]
    Unavailable,
    #[error("Spotify setup expired or was already consumed")]
    SetupExpired,
    #[error("connector account was not found")]
    NotFound,
    #[error("connector credentials could not be encrypted or decrypted")]
    Credentials,
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Storage(#[from] StorageError),
}

pub type Result<T> = std::result::Result<T, ConnectionError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Spotify,
    PlayStation,
}

impl Provider {
    fn module(self) -> &'static str {
        match self {
            Self::Spotify => spotify::MODULE,
            Self::PlayStation => playstation::MODULE,
        }
    }

    fn resource(self) -> &'static str {
        match self {
            Self::Spotify => spotify::PLAYBACK,
            Self::PlayStation => playstation::GAMES,
        }
    }

    fn from_row(row: &QueryResult) -> Result<Self> {
        match column::<String>(row, "provider")?.as_str() {
            spotify::MODULE => Ok(Self::Spotify),
            playstation::MODULE => Ok(Self::PlayStation),
            _ => Err(StorageError::Backend.into()),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SpotifyLink {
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
}

impl ConnectionService {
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
        })
    }

    pub async fn begin_spotify_link(&self, tenant: Uuid) -> Result<SpotifyLink> {
        let auth = self.spotify()?.authorize()?;
        let id = Uuid::new_v4();
        let ciphertext = self.cipher.seal(&setup_context(tenant, id), &auth)?;
        let tx = self.storage.admin.begin().await.map_err(backend)?;
        tx.execute(stmt(
            "DELETE FROM vox_connectors.spotify_links WHERE tenant_id = $1 AND expires_at <= now()",
            [tenant.into()],
        ))
        .await
        .map_err(backend)?;
        tx.execute(stmt(
            "INSERT INTO vox_connectors.spotify_links (id, tenant_id, authorization_ciphertext) VALUES ($1, $2, $3)",
            [id.into(), tenant.into(), ciphertext.into()],
        )).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(SpotifyLink {
            id,
            url: auth.url().to_owned(),
        })
    }

    pub async fn complete_spotify_link(
        &self,
        tenant: Uuid,
        setup: Uuid,
        state: &str,
        code: &str,
    ) -> Result<ConnectedAccount> {
        let spotify = self.spotify()?;
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "DELETE FROM vox_connectors.spotify_links
             WHERE id = $1 AND tenant_id = $2 AND expires_at > now() RETURNING authorization_ciphertext",
                [setup.into(), tenant.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(ConnectionError::SetupExpired)?;
        let auth = self.cipher.open(
            &setup_context(tenant, setup),
            column(&row, "authorization_ciphertext")?,
        )?;
        let linked = spotify.link(auth, state, code).await?;
        self.save_account(tenant, Provider::Spotify, linked).await
    }

    pub async fn link_playstation(&self, tenant: Uuid, npsso: &str) -> Result<ConnectedAccount> {
        let linked = self.playstation()?.link(npsso).await?;
        self.save_account(tenant, Provider::PlayStation, linked)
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
    ) -> Result<ConnectedAccount> {
        let credentials = Credentials::from_tokens(linked.tokens)?;
        let manifest = match provider {
            Provider::Spotify => spotify::manifest(),
            Provider::PlayStation => playstation::manifest(),
        };
        self.storage.provision(&manifest).await?;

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
                .grant_in(
                    &tx,
                    tenant,
                    provider.module(),
                    &[Grant::read_write(provider.resource())],
                )
                .await?
                .instance_id(),
        };
        let ciphertext = self
            .cipher
            .seal(&account_context(tenant, instance, provider), &credentials)?;
        let display_name = linked.account.display_name;
        tx.execute(stmt(
            "INSERT INTO vox_connectors.accounts (instance_id, tenant_id, provider, account_id, display_name, credentials)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (tenant_id, provider, account_id) DO UPDATE
             SET instance_id = EXCLUDED.instance_id, display_name = EXCLUDED.display_name, credentials = EXCLUDED.credentials",
            [
                instance.into(), tenant.into(), provider.module().into(), account_id.clone().into(),
                display_name.clone().into(), ciphertext.into(),
            ],
        )).await.map_err(backend)?;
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
        if force || credentials.access_expires_at <= now + TimeDelta::seconds(60) {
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

fn setup_context(tenant: Uuid, id: Uuid) -> String {
    format!("vox-connectors/spotify-link/v1/{tenant}/{id}")
}

fn account_context(tenant: Uuid, instance: Uuid, provider: Provider) -> String {
    format!(
        "vox-connectors/account/v1/{tenant}/{instance}/{}",
        provider.module()
    )
}
