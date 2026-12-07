use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseTransaction, QueryFilter, QueryOrder, QuerySelect, Set};
use vox_connections::{Receipt, Result as StorageResult, SourceRef};

use crate::provisioning::{Registered, registered, resource_lock};
use crate::{ScopedStorage, backend};

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "Text")]
pub enum ChangeKind {
    #[sea_orm(string_value = "created")]
    Created,
    #[sea_orm(string_value = "updated")]
    Updated,
    #[sea_orm(string_value = "deleted")]
    Deleted,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub id: Uuid,
    pub source: SourceRef,
    pub revision: i64,
    pub schema_version: i32,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(schema_name = "vox_storage", table_name = "changes")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub instance_id: Uuid,
    pub resource_id: Uuid,
    pub record_id: Uuid,
    pub revision: i64,
    pub schema_version: i32,
    pub kind: ChangeKind,
}

#[derive(Clone, Copy, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

impl ScopedStorage {
    pub(crate) async fn record_change(
        &self,
        tx: &DatabaseTransaction,
        resource: &Registered,
        receipt: &Receipt,
        kind: ChangeKind,
    ) -> StorageResult<()> {
        let change = Uuid::new_v4();
        ActiveModel {
            id: Set(change),
            tenant_id: Set(self.tenant),
            instance_id: Set(self.instance),
            resource_id: Set(resource.id),
            record_id: Set(receipt.source.record_id),
            revision: Set(receipt.revision),
            schema_version: Set(resource.resource.version),
            kind: Set(kind),
        }
        .insert(tx)
        .await
        .map_err(backend)?;
        tx.execute(crate::stmt(
            "INSERT INTO vox_storage.module_deliveries (link_id, change_id)
             SELECT l.id, $1 FROM vox_storage.module_links l
             WHERE l.tenant_id = $2 AND l.source_instance = $3 AND l.source_module = $4 AND l.source_resource = $5",
            [change.into(), self.tenant.into(), self.instance.into(), self.module.clone().into(),
             resource.resource.name.clone().into()],
        )).await.map_err(backend)?;
        Ok(())
    }

    /// Inspect up to 100 retained changes for this resource. A worker will own delivery.
    pub async fn changes(&self, resource: &str) -> StorageResult<Vec<Change>> {
        let (tx, _) = self
            .transaction(Some(resource), crate::policy::Operation::Read)
            .await?;
        resource_lock(&tx, &self.module, resource, true).await?;
        let definition = registered(&tx, &self.module, resource)
            .await?
            .ok_or(vox_connections::StorageError::NotFound)?;
        let changes = Entity::find()
            .filter(Column::TenantId.eq(self.tenant))
            .filter(Column::InstanceId.eq(self.instance))
            .filter(Column::ResourceId.eq(definition.id))
            .order_by_asc(Column::RecordId)
            .order_by_asc(Column::Revision)
            .limit(100)
            .all(&tx)
            .await
            .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(changes
            .into_iter()
            .map(|change| Change {
                id: change.id,
                source: SourceRef {
                    instance_id: change.instance_id,
                    resource: resource.to_owned(),
                    record_id: change.record_id,
                },
                revision: change.revision,
                schema_version: change.schema_version,
                kind: change.kind,
            })
            .collect())
    }
}
