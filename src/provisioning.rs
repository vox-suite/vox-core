use sea_orm::{ConnectionTrait, DatabaseTransaction, TransactionTrait};
use uuid::Uuid;
use vox_connections::{Field, FieldType, Manifest, Resource, Result, StorageError};

use crate::{StorageHost, backend, column, stmt};

pub(crate) struct Registered {
    pub(crate) id: Uuid,
    pub(crate) resource: Resource,
}

impl Registered {
    pub(crate) fn table(&self) -> String {
        format!("r_{}", self.id.simple())
    }
}

pub(crate) async fn resource_lock(
    tx: &DatabaseTransaction,
    module: &str,
    resource: &str,
    shared: bool,
) -> Result<()> {
    let lock = if shared {
        "pg_advisory_xact_lock_shared"
    } else {
        "pg_advisory_xact_lock"
    };
    tx.query_one(stmt(
        format!("SELECT {lock}(hashtextextended($1, 0))"),
        [format!("vox_storage:{module}:{resource}").into()],
    ))
    .await
    .map_err(backend)?;
    Ok(())
}

pub(crate) async fn registered<C: ConnectionTrait>(
    db: &C,
    module: &str,
    resource: &str,
) -> Result<Option<Registered>> {
    db.query_one(stmt(
        "SELECT id, declaration FROM vox_storage.resources WHERE module = $1 AND name = $2",
        [module.into(), resource.into()],
    ))
    .await
    .map_err(backend)?
    .map(|row| {
        Ok(Registered {
            id: column(&row, "id")?,
            resource: serde_json::from_value(column(&row, "declaration")?)
                .map_err(|_| StorageError::Backend)?,
        })
    })
    .transpose()
}

fn field_sql(name: &str, field: &Field) -> String {
    let sql_type = match field.kind {
        FieldType::Text
        | FieldType::Choice
        | FieldType::Color
        | FieldType::Url
        | FieldType::Email
        | FieldType::Phone
        | FieldType::TimeZone
        | FieldType::Markdown => "text",
        FieldType::Boolean => "boolean",
        FieldType::Integer | FieldType::Duration => "bigint",
        FieldType::Decimal => "numeric",
        FieldType::Id => "uuid",
        FieldType::Instant => "timestamptz",
        FieldType::Float => "double precision",
        FieldType::Date => "date",
        FieldType::Time => "time without time zone",
        FieldType::LocalDatetime => "timestamp without time zone",
        FieldType::Object | FieldType::List | FieldType::RecordRef => "jsonb",
    };
    let constraint = if field.required && !field.nullable {
        " NOT NULL"
    } else {
        ""
    };
    format!("f_{name} {sql_type}{constraint}")
}

impl StorageHost {
    pub async fn provision(&self, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;
        let tx = self.admin.begin().await.map_err(backend)?;
        let mut declarations: Vec<_> = manifest.resources.iter().collect();
        declarations.sort_unstable_by_key(|resource| &resource.name);
        for resource in declarations {
            resource_lock(&tx, &manifest.module, &resource.name, false).await?;
            let current = registered(&tx, &manifest.module, &resource.name).await?;
            if let Some(current) = current {
                if &current.resource == resource {
                    continue;
                }
                verify_upgrade(&current.resource, resource)?;
                for (name, field) in &resource.fields {
                    if !current.resource.fields.contains_key(name) {
                        let column = field_sql(name, field);
                        tx.execute_unprepared(&format!(
                            "ALTER TABLE vox_storage.{} ADD COLUMN {}",
                            current.table(),
                            column,
                        ))
                        .await
                        .map_err(backend)?;
                    }
                }
                tx.execute(stmt(
                    "UPDATE vox_storage.resources SET declaration = $1 WHERE id = $2",
                    [
                        serde_json::to_value(resource)
                            .map_err(|_| StorageError::Backend)?
                            .into(),
                        current.id.into(),
                    ],
                ))
                .await
                .map_err(backend)?;
            } else {
                if resource.version != 1 {
                    return Err(StorageError::SchemaConflict);
                }
                create_resource(&tx, &manifest.module, resource).await?;
            }
        }
        tx.commit().await.map_err(backend)
    }
}

fn verify_upgrade(current: &Resource, next: &Resource) -> Result<()> {
    if current.version.checked_add(1) != Some(next.version)
        || current.provider_keys != next.provider_keys
        || current
            .fields
            .iter()
            .any(|(name, field)| next.fields.get(name) != Some(field))
        || next.fields.iter().any(|(name, field)| {
            !current.fields.contains_key(name) && (field.required || !field.nullable)
        })
    {
        return Err(StorageError::SchemaConflict);
    }
    Ok(())
}

async fn create_resource(
    tx: &DatabaseTransaction,
    module: &str,
    resource: &Resource,
) -> Result<()> {
    let id = Uuid::new_v4();
    let table = format!("vox_storage.r_{}", id.simple());
    let columns: String = resource
        .fields
        .iter()
        .map(|(name, field)| format!(", {}", field_sql(name, field)))
        .collect();
    // The UUID table name and validated, prefixed field names are the only interpolated identifiers.
    tx.execute_unprepared(&format!(
        "CREATE TABLE {table} (
            id uuid PRIMARY KEY,
            tenant_id uuid NOT NULL,
            instance_id uuid NOT NULL,
            provider_key text,
            provider_revision bigint,
            revision bigint NOT NULL,
            created_at timestamptz NOT NULL DEFAULT statement_timestamp(),
            updated_at timestamptz NOT NULL DEFAULT statement_timestamp(),
            deleted_at timestamptz
            {columns},
            UNIQUE (tenant_id, instance_id, provider_key),
            FOREIGN KEY (tenant_id, instance_id) REFERENCES vox_storage.bindings (tenant_id, instance_id)
        );
        CREATE INDEX ON {table} (tenant_id, instance_id, id) WHERE deleted_at IS NULL;
        ALTER TABLE {table} ENABLE ROW LEVEL SECURITY;
        CREATE POLICY storage_scope ON {table} TO vox_storage_runtime
            USING (vox_storage.in_scope(tenant_id, instance_id));
        GRANT SELECT, INSERT, UPDATE ON {table} TO vox_storage_runtime"
    )).await.map_err(backend)?;
    // Module and resource names have passed manifest identifier validation.
    tx.execute_unprepared(&format!(
        "CREATE TRIGGER require_delete_grant BEFORE UPDATE OF deleted_at ON {table}
         FOR EACH ROW EXECUTE FUNCTION vox_storage.require_delete_grant('{module}', '{}')",
        resource.name,
    ))
    .await
    .map_err(backend)?;
    tx.execute(stmt(
        "INSERT INTO vox_storage.resources (id, module, name, declaration) VALUES ($1, $2, $3, $4)",
        [
            id.into(),
            module.into(),
            resource.name.clone().into(),
            serde_json::to_value(resource)
                .map_err(|_| StorageError::Backend)?
                .into(),
        ],
    ))
    .await
    .map_err(backend)?;
    Ok(())
}
