use std::collections::HashMap;
use std::sync::Arc;

use sea_orm::{ConnectionTrait, TransactionTrait};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vox_connections::providers::{LinkedAccount, ProviderError};

use super::{ConnectionError, ConnectionService, OAuthLink, Provider, Result};
use crate::{backend, column, stmt};

const OWNED_EVENTS: &str = "https://www.googleapis.com/auth/calendar.events.owned";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum GoogleGrant {
    CalendarWrite {
        instance: Uuid,
        authorization: vox_connections::providers::google::Authorization,
    },
    Ordinary(vox_connections::providers::google::Authorization),
}

impl ConnectionService {
    pub async fn begin_oauth_link(&self, tenant: Uuid, provider: Provider) -> Result<OAuthLink> {
        self.begin_authorization(tenant, provider, None).await
    }
    pub(super) async fn begin_authorization(
        &self,
        tenant: Uuid,
        provider: Provider,
        write_instance: Option<Uuid>,
    ) -> Result<OAuthLink> {
        let id = Uuid::new_v4();
        let context = setup_context(tenant, id);
        let (url, state, ciphertext) = match provider {
            Provider::Spotify => {
                let authorization = self.spotify()?.authorize()?;
                let url =
                    url::Url::parse(authorization.url()).map_err(|_| ProviderError::Response)?;
                let state = url
                    .query_pairs()
                    .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
                    .ok_or(ProviderError::Response)?;
                (url, state, self.cipher.seal(&context, &authorization)?)
            }
            Provider::GoogleCalendar | Provider::Gmail => {
                let (client, redirect) = self.google(provider)?;
                let state = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
                let (mut url, authorization) =
                    client.authorize(provider.google_kind()?, redirect, state.clone())?;
                let grant = if let Some(instance) = write_instance {
                    if provider != Provider::GoogleCalendar {
                        return Err(ConnectionError::Unavailable);
                    }
                    let params: Vec<_> = url
                        .query_pairs()
                        .map(|(k, v)| {
                            let val = if k == "scope" {
                                format!("{v} {OWNED_EVENTS}")
                            } else {
                                v.into_owned()
                            };
                            (k.into_owned(), val)
                        })
                        .collect();
                    url.query_pairs_mut().clear().extend_pairs(params);
                    GoogleGrant::CalendarWrite {
                        instance,
                        authorization,
                    }
                } else {
                    GoogleGrant::Ordinary(authorization)
                };
                (url, state, self.cipher.seal(&context, &grant)?)
            }
            Provider::Steam => {
                let (client, callback) = self.steam()?;
                let state = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
                let mut return_to = callback.clone();
                return_to.query_pairs_mut().append_pair("state", &state);
                let url = client.authorization_url(&return_to)?;
                (url, state, self.cipher.seal(&context, &return_to.as_str())?)
            }
            _ => return Err(ConnectionError::Unavailable),
        };
        let tx = self.storage.admin.begin().await.map_err(backend)?;
        tx.execute(stmt(
            "DELETE FROM vox_connectors.spotify_links
             WHERE tenant_id = $1 AND expires_at <= now() - interval '10 minutes'",
            [tenant.into()],
        ))
        .await
        .map_err(backend)?;
        tx.execute(stmt(
            "INSERT INTO vox_connectors.spotify_links (id, tenant_id, authorization_ciphertext, state_hash, provider)
             VALUES ($1, $2, $3, $4, $5)",
            [id.into(), tenant.into(), ciphertext.into(), state_hash(&state).into(), provider.module().into()],
        )).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(OAuthLink {
            id,
            url: url.into(),
        })
    }

    pub async fn oauth_callback(
        &self,
        google: bool,
        state: &str,
        code: Option<&str>,
        scope: Option<&str>,
    ) -> Result<()> {
        if state.is_empty() || state.len() > 256 {
            return Err(ConnectionError::SetupExpired);
        }
        let code = code.filter(|value| !value.is_empty() && value.len() <= 4096);
        let status = if code.is_some() {
            "exchanging"
        } else {
            "failed"
        };
        let row = self.storage.admin.query_one(stmt(
            "UPDATE vox_connectors.spotify_links SET status = $2,
                 authorization_ciphertext = CASE WHEN $2 = 'failed' THEN NULL ELSE authorization_ciphertext END
             WHERE state_hash = $1 AND status = 'pending' AND expires_at > now()
               AND CASE WHEN $3 THEN provider IN ('google_calendar', 'gmail') ELSE provider = 'spotify' END
             RETURNING id, tenant_id, provider, authorization_ciphertext",
            [state_hash(state).into(), status.into(), google.into()],
        )).await.map_err(backend)?.ok_or(ConnectionError::SetupExpired)?;
        let code = code.ok_or(ProviderError::Authorization)?;
        let tenant = column(&row, "tenant_id")?;
        let setup = column(&row, "id")?;
        let provider = Provider::from_row(&row)?;
        let context = setup_context(tenant, setup);
        let ciphertext: Vec<u8> = column(&row, "authorization_ciphertext")?;
        let result = async {
            let mut write_instance = None;
            let linked: LinkedAccount = if google {
                let authorization = match self.cipher.open(&context, ciphertext)? {
                    GoogleGrant::Ordinary(auth) => auth,
                    GoogleGrant::CalendarWrite {
                        instance,
                        authorization,
                    } => {
                        // The callback can narrow consent. Google still enforces the
                        // actual grant on each API request.
                        if !scope
                            .is_some_and(|s| s.split_ascii_whitespace().any(|v| v == OWNED_EVENTS))
                        {
                            return Err(ProviderError::Authorization.into());
                        }
                        write_instance = Some(instance);
                        authorization
                    }
                };
                self.google(provider)?
                    .0
                    .link(provider.google_kind()?, authorization, state, code)
                    .await?
            } else {
                self.spotify()?
                    .link(self.cipher.open(&context, ciphertext)?, state, code)
                    .await?
            };
            self.save_authorized_account(tenant, provider, linked, Some(setup), write_instance)
                .await?;
            Ok(())
        }
        .await;
        if result.is_err() {
            self.storage.admin.execute(stmt(
                "UPDATE vox_connectors.spotify_links SET status = 'failed', authorization_ciphertext = NULL
                 WHERE tenant_id = $1 AND id = $2 AND status = 'exchanging'",
                [tenant.into(), setup.into()],
            )).await.map_err(backend)?;
        }
        result
    }

    pub async fn steam_callback(self: &Arc<Self>, query: HashMap<String, String>) -> Result<()> {
        let (client, _) = self.steam()?;
        let state = query
            .get("state")
            .filter(|value| value.len() == 64)
            .ok_or(ConnectionError::SetupExpired)?;
        let row = self.storage.admin.query_one(stmt(
            "UPDATE vox_connectors.spotify_links SET status = 'exchanging'
             WHERE state_hash = $1 AND status = 'pending' AND expires_at > now() AND provider = 'steam'
             RETURNING id, tenant_id, authorization_ciphertext",
            [state_hash(state).into()],
        )).await.map_err(backend)?.ok_or(ConnectionError::SetupExpired)?;
        let tenant = column(&row, "tenant_id")?;
        let setup = column(&row, "id")?;
        let result = async {
            let return_to: String = self.cipher.open(
                &setup_context(tenant, setup),
                column(&row, "authorization_ciphertext")?,
            )?;
            let return_to = url::Url::parse(&return_to).map_err(|_| ProviderError::Response)?;
            let linked = client.link(&return_to, &query).await?;
            self.save_account(tenant, Provider::Steam, linked, Some(setup))
                .await
        }
        .await;
        match result {
            Ok(account) => {
                if let Err(error) = self.start_sync(tenant, account.instance_id).await {
                    tracing::debug!(%error, "Steam sync was not queued");
                }
                Ok(())
            }
            Err(error) => {
                self.storage.admin.execute(stmt(
                    "UPDATE vox_connectors.spotify_links SET status = 'failed', authorization_ciphertext = NULL
                     WHERE tenant_id = $1 AND id = $2 AND status = 'exchanging'",
                    [tenant.into(), setup.into()],
                )).await.map_err(backend)?;
                Err(error)
            }
        }
    }

    pub async fn oauth_link_status(
        &self,
        tenant: Uuid,
        provider: Provider,
        setup: Uuid,
    ) -> Result<String> {
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "SELECT CASE WHEN status IN ('pending', 'exchanging') AND expires_at <= now()
                THEN 'expired' ELSE status END AS status
             FROM vox_connectors.spotify_links WHERE tenant_id = $1 AND id = $2 AND provider = $3",
                [tenant.into(), setup.into(), provider.module().into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(ConnectionError::NotFound)?;
        Ok(column(&row, "status")?)
    }

    pub async fn cancel_oauth_link(
        &self,
        tenant: Uuid,
        provider: Provider,
        setup: Uuid,
    ) -> Result<()> {
        let result = self.storage.admin.execute(stmt(
            "UPDATE vox_connectors.spotify_links SET status = 'cancelled', authorization_ciphertext = NULL
             WHERE tenant_id = $1 AND id = $2 AND provider = $3 AND status = 'pending' AND expires_at > now()",
            [tenant.into(), setup.into(), provider.module().into()],
        )).await.map_err(backend)?;
        if result.rows_affected() == 0 {
            return Err(ConnectionError::SetupExpired);
        }
        Ok(())
    }
}

fn state_hash(state: &str) -> Vec<u8> {
    Sha256::digest(state.as_bytes()).to_vec()
}

fn setup_context(tenant: Uuid, id: Uuid) -> String {
    format!("vox-connectors/spotify-link/v1/{tenant}/{id}")
}
