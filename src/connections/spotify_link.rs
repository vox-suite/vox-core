use sea_orm::{ConnectionTrait, TransactionTrait};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vox_connections::providers::ProviderError;

use super::{ConnectedAccount, ConnectionError, ConnectionService, Provider, Result, SpotifyLink};
use crate::{backend, column, stmt};

impl ConnectionService {
    pub async fn begin_spotify_link(&self, tenant: Uuid) -> Result<SpotifyLink> {
        let auth = self.spotify()?.authorize()?;
        let url = url::Url::parse(auth.url()).map_err(|_| ProviderError::Response)?;
        let state = url
            .query_pairs()
            .find_map(|(key, value)| (key == "state").then_some(value))
            .ok_or(ProviderError::Response)?;
        let id = Uuid::new_v4();
        let ciphertext = self.cipher.seal(&setup_context(tenant, id), &auth)?;
        let tx = self.storage.admin.begin().await.map_err(backend)?;
        tx.execute(stmt(
            "DELETE FROM vox_connectors.spotify_links
             WHERE tenant_id = $1 AND expires_at <= now() - interval '10 minutes'",
            [tenant.into()],
        ))
        .await
        .map_err(backend)?;
        tx.execute(stmt(
            "INSERT INTO vox_connectors.spotify_links (id, tenant_id, authorization_ciphertext, state_hash)
             VALUES ($1, $2, $3, $4)",
            [id.into(), tenant.into(), ciphertext.into(), state_hash(&state).into()],
        )).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(SpotifyLink {
            id,
            url: url.into(),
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
                "UPDATE vox_connectors.spotify_links SET status = 'exchanging'
             WHERE id = $1 AND tenant_id = $2 AND expires_at > now() AND status = 'pending'
               AND (state_hash = $3 OR state_hash IS NULL)
             RETURNING authorization_ciphertext",
                [setup.into(), tenant.into(), state_hash(state).into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(ConnectionError::SetupExpired)?;
        let result = async {
            let auth = self.cipher.open(
                &setup_context(tenant, setup),
                column(&row, "authorization_ciphertext")?,
            )?;
            let linked = spotify.link(auth, state, code).await?;
            self.save_account(tenant, Provider::Spotify, linked, Some(setup))
                .await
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

    /// Spotify returns the opaque state to this public callback. Only its original pending row can be claimed.
    pub async fn spotify_callback(&self, state: &str, code: Option<&str>) -> Result<()> {
        if state.is_empty() || state.len() > 256 {
            return Err(ConnectionError::SetupExpired);
        }
        let hash = state_hash(state);
        if let Some(code) = code.filter(|value| !value.is_empty() && value.len() <= 4096) {
            let row = self
                .storage
                .admin
                .query_one(stmt(
                    "SELECT tenant_id, id FROM vox_connectors.spotify_links
                 WHERE state_hash = $1 AND status = 'pending' AND expires_at > now()",
                    [hash.into()],
                ))
                .await
                .map_err(backend)?
                .ok_or(ConnectionError::SetupExpired)?;
            self.complete_spotify_link(
                column(&row, "tenant_id")?,
                column(&row, "id")?,
                state,
                code,
            )
            .await?;
            return Ok(());
        }
        self.storage.admin.execute(stmt(
            "UPDATE vox_connectors.spotify_links SET status = 'failed', authorization_ciphertext = NULL
             WHERE state_hash = $1 AND status = 'pending' AND expires_at > now()",
            [hash.into()],
        )).await.map_err(backend)?;
        Err(ProviderError::Authorization.into())
    }

    pub async fn spotify_link_status(&self, tenant: Uuid, setup: Uuid) -> Result<String> {
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "SELECT CASE WHEN status IN ('pending', 'exchanging') AND expires_at <= now()
                THEN 'expired' ELSE status END AS status
             FROM vox_connectors.spotify_links WHERE tenant_id = $1 AND id = $2",
                [tenant.into(), setup.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(ConnectionError::NotFound)?;
        Ok(column(&row, "status")?)
    }

    pub async fn cancel_spotify_link(&self, tenant: Uuid, setup: Uuid) -> Result<()> {
        let result = self.storage.admin.execute(stmt(
            "UPDATE vox_connectors.spotify_links SET status = 'cancelled', authorization_ciphertext = NULL
             WHERE tenant_id = $1 AND id = $2 AND status = 'pending' AND expires_at > now()",
            [tenant.into(), setup.into()],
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
