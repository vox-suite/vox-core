use sea_orm::{ConnectionTrait, DatabaseConnection};
use serde_json::Value;
use uuid::Uuid;
use vox_connections::providers::SyncCheckpoints;
use vox_connections::{Result, StorageError};

use super::ConnectedAccount;
use crate::{
    activity::{Activity, ActivityBus},
    backend, column, stmt,
};

pub(super) struct PageCheckpoint<'a> {
    pub db: &'a DatabaseConnection,
    pub tenant: Uuid,
    pub account: &'a ConnectedAccount,
    pub run: Option<Uuid>,
    pub activity: Option<&'a ActivityBus>,
}

#[async_trait::async_trait]
impl SyncCheckpoints for PageCheckpoint<'_> {
    async fn load(&self) -> Result<Option<Value>> {
        let row = self
            .db
            .query_one(stmt(
                "SELECT a.page_checkpoint FROM vox_connectors.accounts a
             JOIN vox_storage.bindings b USING (tenant_id, instance_id)
             WHERE a.tenant_id = $1 AND a.instance_id = $2 AND a.provider = $3 AND b.active
               AND a.sync_run_id IS NOT DISTINCT FROM $4::uuid",
                [
                    self.tenant.into(),
                    self.account.instance_id.into(),
                    self.account.provider.module().into(),
                    self.run.into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::StaleSync)?;
        column(&row, "page_checkpoint")
    }

    async fn save(&self, expected: Option<&Value>, next: Option<&Value>) -> Result<()> {
        let step = super::sync_history::checkpoint_step(next);
        let notify = step.is_some() && self.run.is_some();
        let row = self
            .db
            .query_one(stmt(
                "WITH saved AS (
                    UPDATE vox_connectors.accounts a SET page_checkpoint = $5
             FROM vox_storage.bindings b WHERE a.tenant_id = $1 AND a.instance_id = $2
               AND a.provider = $3 AND (b.tenant_id,b.instance_id) = (a.tenant_id,a.instance_id)
               AND b.active AND a.page_checkpoint IS NOT DISTINCT FROM $4::jsonb
               AND a.sync_run_id IS NOT DISTINCT FROM $6::uuid
               RETURNING a.instance_id
             ), recorded AS (
                 UPDATE vox_connectors.sync_runs r
                 SET steps = (CASE WHEN jsonb_array_length(r.steps) >= 24 THEN r.steps - 0 ELSE r.steps END) || $7::jsonb
                 WHERE r.tenant_id = $1 AND r.id = $6
                   AND r.instance_id IN (SELECT instance_id FROM saved) AND $7::jsonb IS NOT NULL
             )
             SELECT EXISTS(SELECT FROM saved) AS saved",
                [
                    self.tenant.into(),
                    self.account.instance_id.into(),
                    self.account.provider.module().into(),
                    expected.cloned().into(),
                    next.cloned().into(),
                    self.run.into(),
                    step.into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Backend)?;
        if !column::<bool>(&row, "saved")? {
            return Err(StorageError::StaleSync);
        }
        if notify && let Some(activity) = self.activity {
            activity.publish(
                self.tenant,
                Activity::ConnectorRunProgress {
                    module: self.account.provider.module(),
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grant, StorageHost, connections::Provider};
    use serde_json::json;
    use vox_connections::providers::google;

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn a_new_run_resumes_the_last_page_and_rejects_the_expired_run() {
        let host = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        let tenant = Uuid::new_v4();
        let kind = google::Kind::Calendar;
        host.provision(&kind.manifest()).await.unwrap();
        let instance = host
            .grant(tenant, kind.module(), &[Grant::read_write(kind.resource())])
            .await
            .unwrap()
            .instance_id();
        let account = ConnectedAccount {
            instance_id: instance,
            provider: Provider::GoogleCalendar,
            account_id: "test".into(),
            display_name: None,
        };
        let run = Uuid::new_v4();
        host.admin.execute(stmt(
            "INSERT INTO vox_connectors.accounts (instance_id, tenant_id, provider, account_id, credentials, sync_run_id)
             VALUES ($1, $2, 'google_calendar', 'test', $3, $4)",
            [instance.into(), tenant.into(), Vec::<u8>::new().into(), run.into()],
        )).await.unwrap();
        let old = PageCheckpoint {
            db: &host.admin,
            tenant,
            account: &account,
            run: Some(run),
            activity: None,
        };
        let page = json!({"next_page": "second"});
        old.save(None, Some(&page)).await.unwrap();

        let resumed = Uuid::new_v4();
        host.admin
            .execute(stmt(
                "UPDATE vox_connectors.accounts SET sync_run_id = $2 WHERE instance_id = $1",
                [instance.into(), resumed.into()],
            ))
            .await
            .unwrap();
        let current = PageCheckpoint {
            run: Some(resumed),
            ..old
        };
        assert!(matches!(
            old.save(Some(&page), None).await,
            Err(StorageError::StaleSync)
        ));
        assert_eq!(current.load().await.unwrap(), Some(page.clone()));
        assert!(matches!(
            current.save(None, None).await,
            Err(StorageError::StaleSync)
        ));
        current.save(Some(&page), None).await.unwrap();
        assert_eq!(current.load().await.unwrap(), None);
    }
}
