use sea_orm::ConnectionTrait;
use serde_json::Value;
use uuid::Uuid;
use vox_connections::providers::spotify::{HistoryCheckpoint, HistoryCheckpoints};
use vox_connections::{Result, StorageError};

use super::ConnectionService;
use crate::{backend, column, stmt};

pub(super) struct Checkpoints<'a> {
    service: &'a ConnectionService,
    tenant: Uuid,
    instance: Uuid,
}

impl<'a> Checkpoints<'a> {
    pub(super) fn new(service: &'a ConnectionService, tenant: Uuid, instance: Uuid) -> Self {
        Self {
            service,
            tenant,
            instance,
        }
    }
}

#[async_trait::async_trait]
impl HistoryCheckpoints for Checkpoints<'_> {
    async fn load(&self) -> Result<Option<HistoryCheckpoint>> {
        let row = self
            .service
            .storage
            .admin
            .query_one(stmt(
                "SELECT a.spotify_history_checkpoint FROM vox_connectors.accounts a
             JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND a.instance_id = $2 AND a.provider = 'spotify' AND b.active",
                [self.tenant.into(), self.instance.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Denied)?;
        let value: Option<Value> = column(&row, "spotify_history_checkpoint")?;
        value
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| StorageError::Backend)
    }

    async fn save(
        &self,
        expected: Option<&HistoryCheckpoint>,
        next: &HistoryCheckpoint,
    ) -> Result<()> {
        let previous = expected
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| StorageError::Backend)?;
        let next = serde_json::to_value(next).map_err(|_| StorageError::Backend)?;
        let result = self.service.storage.admin.execute(stmt(
            "UPDATE vox_connectors.accounts a SET spotify_history_checkpoint = $4
             FROM vox_storage.bindings b WHERE a.tenant_id = $1 AND a.instance_id = $2
             AND a.provider = 'spotify' AND (a.tenant_id, a.instance_id) = (b.tenant_id, b.instance_id)
             AND b.active AND a.spotify_history_checkpoint IS NOT DISTINCT FROM $3::jsonb",
            [self.tenant.into(), self.instance.into(), previous.into(), next.into()],
        )).await.map_err(backend)?;
        match result.rows_affected() {
            1 => Ok(()),
            _ => Err(StorageError::StaleSync),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vox_connections::providers::spotify;

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn checkpoint_writes_require_the_current_value_and_active_account() {
        let storage = crate::StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        storage.provision(&spotify::manifest()).await.unwrap();
        let tenant = Uuid::new_v4();
        let instance = storage
            .grant(
                tenant,
                spotify::MODULE,
                &[crate::Grant::read_write(spotify::PLAYBACK)],
            )
            .await
            .unwrap()
            .instance_id();
        storage.admin.execute(stmt(
            "INSERT INTO vox_connectors.accounts (instance_id, tenant_id, provider, account_id, credentials)
             VALUES ($1, $2, 'spotify', 'fixture', $3)",
            [instance.into(), tenant.into(), Vec::<u8>::new().into()],
        )).await.unwrap();

        let service = ConnectionService::new(storage, &[0; 32], None, None).unwrap();
        let cursor = Checkpoints::new(&service, tenant, instance);
        let first = HistoryCheckpoint::at(100);
        let second = HistoryCheckpoint::at(200);
        assert_eq!(cursor.load().await.unwrap(), None);
        cursor.save(None, &first).await.unwrap();
        assert!(matches!(
            cursor.save(None, &second).await,
            Err(StorageError::StaleSync)
        ));
        cursor.save(Some(&first), &second).await.unwrap();
        assert_eq!(cursor.load().await.unwrap(), Some(second.clone()));

        let foreign = Checkpoints::new(&service, Uuid::new_v4(), instance);
        assert!(matches!(foreign.load().await, Err(StorageError::Denied)));
        service.storage.revoke(tenant, instance).await.unwrap();
        assert!(matches!(
            cursor.save(Some(&second), &first).await,
            Err(StorageError::StaleSync)
        ));
    }
}
