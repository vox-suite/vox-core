pub mod activity;
pub mod agent;
mod changes;
pub mod connections;
pub mod finance;
pub mod home;
pub mod kram;
pub mod meetings;
pub mod module_links;
pub mod modules;
pub mod policy;
mod provisioning;
mod read;
mod records;
pub mod tasks;
pub mod timeline;

use sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr,
    QueryResult, Statement, TransactionTrait, Value,
};
use uuid::Uuid;
use vox_connections::{Manifest, Result, StorageError};

pub use changes::{Change, ChangeKind};
pub use modules::module_catalog;
pub use policy::Grant;
use policy::{Operation, TopologyEdge};

pub struct StorageHost {
    blueprint_objects: Option<connections::blueprints::Snapshots>,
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
    pub(crate) async fn active_module_scope(
        &self,
        db: &impl ConnectionTrait,
        tenant: Uuid,
        module: &str,
    ) -> Result<Option<ScopedStorage>> {
        let row = db
            .query_one(stmt(
                "SELECT instance_id, generation FROM vox_storage.bindings
                 WHERE tenant_id = $1 AND module = $2 AND active",
                [tenant.into(), module.into()],
            ))
            .await
            .map_err(backend)?;
        row.map(|row| {
            Ok(ScopedStorage {
                db: self.runtime.clone(),
                tenant,
                instance: column(&row, "instance_id")?,
                module: module.into(),
                generation: column(&row, "generation")?,
                activity: self.activity.clone(),
            })
        })
        .transpose()
    }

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
            blueprint_objects: None,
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

    /// Create a module scope from the installed contract, never from a caller's requested permissions.
    pub(crate) async fn grant_installed_module_in(
        &self,
        tx: &DatabaseTransaction,
        tenant: Uuid,
        module: &str,
    ) -> Result<ScopedStorage> {
        let spec = modules::spec(module).ok_or(StorageError::NotFound)?;
        let grants: Vec<_> = spec.storage.iter().map(Grant::from_access).collect();
        self.grant_in(tx, tenant, module, &grants).await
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
            let rule = grant.storage_rule(module);
            if rule.operations().is_empty()
                || rule.operations() != grant.rule().operations()
                || !resources.insert(&grant.resource)
            {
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
        let result = self
            .admin
            .execute(stmt(
                "UPDATE vox_storage.bindings SET active = false, generation = generation + 1
             WHERE tenant_id = $1 AND instance_id = $2 AND active",
                [tenant.into(), instance.into()],
            ))
            .await
            .map_err(backend)?;
        if result.rows_affected() > 0 {
            self.activity
                .publish(tenant, activity::Activity::ConnectorStatus);
        }
        Ok(())
    }

    async fn storage_edges(&self, tenant: Uuid) -> Result<Vec<TopologyEdge>> {
        let bindings = crate::read::rows(
            &self.admin,
            stmt(
                "SELECT module, instance_id, grants FROM vox_storage.bindings
             WHERE tenant_id = $1 AND active ORDER BY module, instance_id",
                [tenant.into()],
            ),
        )
        .await?;
        let mut edges = Vec::new();
        for binding in bindings {
            let module: String = column(&binding, "module")?;
            let instance = column(&binding, "instance_id")?;
            let grants: Vec<Grant> = serde_json::from_value(column(&binding, "grants")?)
                .map_err(|_| StorageError::Backend)?;
            edges.extend(
                grants
                    .into_iter()
                    .filter_map(|grant| TopologyEdge::storage(&module, instance, grant)),
            );
        }
        Ok(edges)
    }
}

impl ScopedStorage {
    pub fn instance_id(&self) -> Uuid {
        self.instance
    }

    pub(crate) async fn read_resource(
        &self,
        resource: &str,
    ) -> Result<(DatabaseTransaction, String)> {
        let tx = self.db.begin().await.map_err(backend)?;
        let row = tx
            .query_one(stmt(
                "SELECT binding_grants, resource_id FROM vox_storage.prepare_resource_read($1, $2, $3, $4, $5)",
                [
                    self.tenant.into(),
                    self.instance.into(),
                    self.module.clone().into(),
                    self.generation.into(),
                    resource.into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Denied)?;
        let grants: Vec<Grant> = serde_json::from_value(column(&row, "binding_grants")?)
            .map_err(|_| StorageError::Backend)?;
        if !grants.iter().any(|grant| {
            grant.resource == resource && grant.storage_rule(&self.module).allows(Operation::Read)
        }) {
            return Err(StorageError::Denied);
        }
        let id = column::<Option<Uuid>>(&row, "resource_id")?.ok_or(StorageError::NotFound)?;
        Ok((tx, format!("vox_storage.r_{}", id.simple())))
    }

    pub(crate) async fn transaction(
        &self,
        resource: Option<&str>,
        operation: Operation,
    ) -> Result<(DatabaseTransaction, i64)> {
        self.transaction_for(&[(resource, operation)]).await
    }

    // Verify every grant under the same binding lock for atomic multi-resource changes.
    async fn transaction_for(
        &self,
        requirements: &[(Option<&str>, Operation)],
    ) -> Result<(DatabaseTransaction, i64)> {
        if requirements.is_empty() {
            return Err(StorageError::Denied);
        }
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
        let lock = if requirements.iter().all(|(_, op)| *op == Operation::Read) {
            "FOR SHARE"
        } else {
            "FOR UPDATE"
        };
        let binding = tx.query_one(stmt(
            format!("SELECT grants, sync_fence FROM vox_storage.bindings
                     WHERE tenant_id = $1 AND instance_id = $2 AND module = $3 AND active AND generation = $4 {lock}"),
            [self.tenant.into(), self.instance.into(), self.module.clone().into(), self.generation.into()],
        )).await.map_err(backend)?.ok_or(StorageError::Denied)?;
        let grants: Vec<Grant> = serde_json::from_value(column(&binding, "grants")?)
            .map_err(|_| StorageError::Backend)?;
        for &(resource, operation) in requirements {
            if !grants.iter().any(|grant| {
                resource.is_none_or(|name| name == grant.resource)
                    && grant.storage_rule(&self.module).allows(operation)
            }) {
                return Err(StorageError::Denied);
            }
        }
        if requirements.iter().any(|(_, op)| *op == Operation::Delete) {
            tx.query_one(stmt(
                "SELECT set_config('vox.storage_operation', 'delete', true)",
                [],
            ))
            .await
            .map_err(backend)?;
        }
        Ok((tx, column(&binding, "sync_fence")?))
    }
}
