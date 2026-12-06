pub mod activity;
mod changes;
pub mod connections;
mod provisioning;
mod records;

use sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr,
    QueryResult, Statement, TransactionTrait, Value,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{Manifest, Result, StorageError};

pub use changes::{Change, ChangeKind};

pub struct StorageHost {
    pub(crate) admin: DatabaseConnection,
    runtime: DatabaseConnection,
    pub(crate) activity: activity::ActivityBus,
}

#[derive(Clone)]
pub struct ScopedStorage {
    db: DatabaseConnection,
    tenant: Uuid,
    instance: Uuid,
    module: String,
    generation: i64,
    activity: activity::ActivityBus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub resource: String,
    pub read: bool,
    pub write: bool,
}

impl Grant {
    pub fn read_write(resource: &str) -> Self {
        Self {
            resource: resource.to_owned(),
            read: true,
            write: true,
        }
    }
}

pub(crate) fn stmt(sql: impl Into<String>, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

pub(crate) fn backend(error: DbErr) -> StorageError {
    tracing::debug!(database_error = ?error.sql_err().map(|error| std::mem::discriminant(&error)), "storage database operation failed");
    StorageError::Backend
}

pub(crate) fn column<T: sea_orm::TryGetable>(row: &QueryResult, name: &str) -> Result<T> {
    row.try_get("", name).map_err(backend)
}

impl StorageHost {
    pub async fn connect(admin_url: &str, runtime_url: &str) -> Result<Self> {
        let admin = Database::connect(admin_url).await.map_err(backend)?;
        let runtime = Database::connect(runtime_url).await.map_err(backend)?;
        let allowed = runtime
            .query_one(stmt(
                "SELECT pg_has_role(current_user, 'vox_storage_runtime', 'USAGE')
                    AND NOT (rolsuper OR rolbypassrls)
                    AND NOT EXISTS (
                        SELECT FROM pg_namespace WHERE nspname = 'vox_storage'
                        AND pg_has_role(nspowner, 'USAGE')
                    ) AS allowed
             FROM pg_roles WHERE rolname = current_user",
                [],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Denied)?;
        if !column::<bool>(&allowed, "allowed")? {
            return Err(StorageError::Denied);
        }
        Ok(Self {
            admin,
            runtime,
            activity: activity::ActivityBus::default(),
        })
    }

    /// Called by trusted host code after resolving the user and module.
    pub async fn grant(
        &self,
        tenant: Uuid,
        module: &str,
        grants: &[Grant],
    ) -> Result<ScopedStorage> {
        let tx = self.admin.begin().await.map_err(backend)?;
        let storage = self.grant_in(&tx, tenant, module, grants).await?;
        tx.commit().await.map_err(backend)?;
        Ok(storage)
    }

    async fn grant_in(
        &self,
        tx: &DatabaseTransaction,
        tenant: Uuid,
        module: &str,
        grants: &[Grant],
    ) -> Result<ScopedStorage> {
        Manifest {
            module: module.to_owned(),
            resources: Vec::new(),
        }
        .validate()?;
        let mut resources = std::collections::BTreeSet::new();
        for grant in grants {
            if (!grant.read && !grant.write) || !resources.insert(&grant.resource) {
                return Err(StorageError::Invalid("invalid resource grants".into()));
            }
            if provisioning::registered(tx, module, &grant.resource)
                .await?
                .is_none()
            {
                return Err(StorageError::NotFound);
            }
        }
        let instance = Uuid::new_v4();
        let grants = serde_json::to_value(grants).map_err(|_| StorageError::Backend)?;
        let binding = tx
            .query_one(stmt(
                "INSERT INTO vox_storage.bindings (instance_id, tenant_id, module, grants)
             VALUES ($1, $2, $3, $4) RETURNING generation",
                [instance.into(), tenant.into(), module.into(), grants.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Backend)?;
        Ok(ScopedStorage {
            db: self.runtime.clone(),
            tenant,
            instance,
            module: module.to_owned(),
            generation: column(&binding, "generation")?,
            activity: self.activity.clone(),
        })
    }

    /// Reopen a persisted binding using the tenant resolved by the host.
    pub async fn open(&self, tenant: Uuid, instance: Uuid) -> Result<ScopedStorage> {
        let row = self
            .admin
            .query_one(stmt(
                "SELECT module, generation FROM vox_storage.bindings
             WHERE tenant_id = $1 AND instance_id = $2 AND active",
                [tenant.into(), instance.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Denied)?;
        Ok(ScopedStorage {
            db: self.runtime.clone(),
            tenant,
            instance,
            module: column(&row, "module")?,
            generation: column(&row, "generation")?,
            activity: self.activity.clone(),
        })
    }

    /// Revocation serializes with the binding lock held by in-flight operations.
    pub async fn revoke(&self, tenant: Uuid, instance: Uuid) -> Result<()> {
        self.admin
            .execute(stmt(
                "UPDATE vox_storage.bindings SET active = false, generation = generation + 1
             WHERE tenant_id = $1 AND instance_id = $2 AND active",
                [tenant.into(), instance.into()],
            ))
            .await
            .map_err(backend)?;
        Ok(())
    }
}

impl ScopedStorage {
    pub fn instance_id(&self) -> Uuid {
        self.instance
    }

    pub(crate) async fn transaction(
        &self,
        resource: Option<&str>,
        write: bool,
    ) -> Result<(DatabaseTransaction, i64)> {
        let tx = self.db.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT set_config('vox.tenant_id', $1, true), set_config('vox.instance_id', $2, true)",
            [
                self.tenant.to_string().into(),
                self.instance.to_string().into(),
            ],
        ))
        .await
        .map_err(backend)?;
        let lock = if write { "FOR UPDATE" } else { "FOR SHARE" };
        let binding = tx.query_one(stmt(
            format!("SELECT grants, sync_fence FROM vox_storage.bindings
                     WHERE tenant_id = $1 AND instance_id = $2 AND module = $3 AND active AND generation = $4 {lock}"),
            [self.tenant.into(), self.instance.into(), self.module.clone().into(), self.generation.into()],
        )).await.map_err(backend)?.ok_or(StorageError::Denied)?;
        let grants: Vec<Grant> = serde_json::from_value(column(&binding, "grants")?)
            .map_err(|_| StorageError::Backend)?;
        if !grants.iter().any(|grant| {
            resource.is_none_or(|name| name == grant.resource)
                && if write { grant.write } else { grant.read }
        }) {
            return Err(StorageError::Denied);
        }
        Ok((tx, column(&binding, "sync_fence")?))
    }
}
