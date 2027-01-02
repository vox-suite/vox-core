mod instant_range;
pub(crate) mod memory;
mod timeline_projection;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use sea_orm::sea_query::{Alias, Expr, Order, Query, SelectStatement};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbBackend, QueryResult, Value};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vox_connections::{
    Create, Data, Delete, FieldType, Page, Receipt, Record, Result, SourceOrder, SourceRef,
    Storage, StorageError, Update, Upsert, Upserted,
};

use crate::policy::Operation;
use crate::provisioning::{Registered, registered, resource_lock};
use crate::{ChangeKind, ScopedStorage, activity::Activity, backend, column, stmt};

struct ResourceTransaction<'a> {
    scope: &'a ScopedStorage,
    tx: DatabaseTransaction,
    resource: Registered,
    fence: i64,
    changed: bool,
    operation: Operation,
}

struct Stored {
    record: Record,
    deleted: bool,
    provider_revision: Option<i64>,
}

impl ScopedStorage {
    pub(crate) async fn check_blueprint_read(&self) -> Result<()> {
        if self.module != crate::connections::blueprints::MODULE {
            return Err(StorageError::Denied);
        }
        self.resource("sheets", Operation::Read)
            .await?
            .tx
            .commit()
            .await
            .map_err(backend)
    }
    // Never select the compressed drawing or conversation for a library listing.
    pub(crate) async fn blueprint_headers(&self) -> Result<Vec<serde_json::Value>> {
        if self.module != crate::connections::blueprints::MODULE {
            return Err(StorageError::Denied);
        }
        let store = self.resource("sheets", Operation::Read).await?;
        let mut query = store.select();
        query
            .clear_selects()
            .columns(
                [
                    "id",
                    "f_title",
                    "updated_at",
                    "revision",
                    "f_sources",
                    "f_view",
                ]
                .map(Alias::new),
            )
            .and_where(Expr::col(Alias::new("deleted_at")).is_null())
            .order_by(Alias::new("updated_at"), Order::Desc);
        let rows = store
            .tx
            .query_all(DbBackend::Postgres.build(&query))
            .await
            .map_err(backend)?;
        store.tx.commit().await.map_err(backend)?;
        rows.iter()
            .map(|row| {
                Ok(serde_json::json!({
                    "id":column::<Uuid>(row,"id")?,
                    "title":column::<String>(row,"f_title")?,
                    "view":column::<Option<serde_json::Value>>(row,"f_view")?,
                    "sources":column::<Option<serde_json::Value>>(row,"f_sources")?,
                    "revision":column::<i64>(row,"revision")?,
                    "updated":column::<DateTime<Utc>>(row,"updated_at")?
                }))
            })
            .collect()
    }

    pub(crate) async fn read_bound(
        &self,
        resource: &str,
        id: Uuid,
    ) -> Result<(Option<Record>, DatabaseTransaction)> {
        let store = self.resource(resource, Operation::Read).await?;
        let stored = store.find(Expr::col(Alias::new("id")).eq(id)).await?;
        let record = stored
            .filter(|stored| !stored.deleted)
            .map(|stored| stored.record);
        Ok((record, store.tx))
    }

    async fn resource(&self, name: &str, operation: Operation) -> Result<ResourceTransaction<'_>> {
        let (tx, fence) = self.transaction(Some(name), operation).await?;
        resource_lock(&tx, &self.module, name, true).await?;
        let resource = registered(&tx, &self.module, name)
            .await?
            .ok_or(StorageError::NotFound)?;
        Ok(ResourceTransaction {
            scope: self,
            tx,
            resource,
            fence,
            changed: false,
            operation,
        })
    }
}

impl ResourceTransaction<'_> {
    async fn page(self, query: SelectStatement, limit: u32) -> Result<(Vec<Record>, bool)> {
        let mut rows = self
            .tx
            .query_all(DbBackend::Postgres.build(&query))
            .await
            .map_err(backend)?;
        let has_next = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let records = rows
            .into_iter()
            .map(|row| self.decode(row).map(|stored| stored.record))
            .collect::<Result<Vec<_>>>()?;
        self.tx.commit().await.map_err(backend)?;
        Ok((records, has_next))
    }
    fn table(&self) -> (Alias, Alias) {
        (Alias::new("vox_storage"), Alias::new(self.resource.table()))
    }

    fn receipt(&self, id: Uuid, revision: i64) -> Receipt {
        Receipt {
            source: SourceRef {
                instance_id: self.scope.instance,
                resource: self.resource.resource.name.clone(),
                record_id: id,
            },
            revision,
        }
    }

    fn select(&self) -> SelectStatement {
        Query::select()
            .expr(Expr::cust("*"))
            .from(self.table())
            .and_where(Expr::col(Alias::new("tenant_id")).eq(self.scope.tenant))
            .and_where(Expr::col(Alias::new("instance_id")).eq(self.scope.instance))
            .to_owned()
    }

    fn decode(&self, row: QueryResult) -> Result<Stored> {
        let mut data = Data::new();
        for (name, field) in &self.resource.resource.fields {
            let col = format!("f_{name}");
            let value = match field.kind {
                FieldType::Text
                | FieldType::Choice
                | FieldType::Color
                | FieldType::Url
                | FieldType::Email
                | FieldType::Phone
                | FieldType::TimeZone
                | FieldType::Markdown => {
                    column::<Option<String>>(&row, &col)?.map(serde_json::Value::from)
                }
                FieldType::Boolean => {
                    column::<Option<bool>>(&row, &col)?.map(serde_json::Value::from)
                }
                FieldType::Integer | FieldType::Duration => {
                    column::<Option<i64>>(&row, &col)?.map(|n| n.to_string().into())
                }
                FieldType::Decimal => {
                    column::<Option<Decimal>>(&row, &col)?.map(|n| n.normalize().to_string().into())
                }
                FieldType::Id => {
                    column::<Option<Uuid>>(&row, &col)?.map(|id| id.to_string().into())
                }
                FieldType::Instant => column::<Option<DateTime<Utc>>>(&row, &col)?
                    .map(|time| time.to_rfc3339_opts(SecondsFormat::AutoSi, true).into()),
                FieldType::Float => column::<Option<f64>>(&row, &col)?
                    .map(|value| {
                        serde_json::Number::from_f64(value)
                            .map(serde_json::Value::Number)
                            .ok_or(StorageError::Backend)
                    })
                    .transpose()?,
                FieldType::Date => {
                    column::<Option<NaiveDate>>(&row, &col)?.map(|date| date.to_string().into())
                }
                FieldType::Time => {
                    column::<Option<NaiveTime>>(&row, &col)?.map(|time| time.to_string().into())
                }
                FieldType::LocalDatetime => column::<Option<NaiveDateTime>>(&row, &col)?
                    .map(|time| format!("{}T{}", time.date(), time.time()).into()),
                FieldType::Object | FieldType::List | FieldType::RecordRef => {
                    column::<Option<serde_json::Value>>(&row, &col)?
                        .map(|value| field.normalize(value).map_err(|_| StorageError::Backend))
                        .transpose()?
                }
            };
            if let Some(value) = value.or_else(|| field.nullable.then_some(serde_json::Value::Null))
            {
                data.insert(name.clone(), value);
            }
        }
        Ok(Stored {
            record: Record {
                receipt: self.receipt(column(&row, "id")?, column(&row, "revision")?),
                schema_version: self.resource.resource.version,
                created_at: column(&row, "created_at")?,
                updated_at: column(&row, "updated_at")?,
                data,
            },
            deleted: column::<Option<DateTime<Utc>>>(&row, "deleted_at")?.is_some(),
            provider_revision: column(&row, "provider_revision")?,
        })
    }

    async fn find(&self, condition: sea_orm::sea_query::SimpleExpr) -> Result<Option<Stored>> {
        let query = self.select().and_where(condition).to_owned();
        self.tx
            .query_one(DbBackend::Postgres.build(&query))
            .await
            .map_err(backend)?
            .map(|row| self.decode(row))
            .transpose()
    }

    fn validate(&self, version: i32, data: Data) -> Result<Data> {
        if version != self.resource.resource.version {
            return Err(StorageError::SchemaConflict);
        }
        self.resource.resource.normalize(data)
    }

    fn columns_and_values(&self, data: &Data) -> Result<Vec<(Alias, Value)>> {
        self.resource
            .resource
            .fields
            .iter()
            .map(|(name, field)| {
                let text = data.get(name).and_then(serde_json::Value::as_str);
                let value = match field.kind {
                    FieldType::Text
                    | FieldType::Choice
                    | FieldType::Color
                    | FieldType::Url
                    | FieldType::Email
                    | FieldType::Phone
                    | FieldType::TimeZone
                    | FieldType::Markdown => text.map(str::to_owned).into(),
                    FieldType::Boolean => {
                        data.get(name).and_then(serde_json::Value::as_bool).into()
                    }
                    FieldType::Integer | FieldType::Duration => text
                        .map(str::parse::<i64>)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .into(),
                    FieldType::Decimal => text
                        .map(Decimal::from_str_exact)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .into(),
                    FieldType::Id => text
                        .map(Uuid::parse_str)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .into(),
                    FieldType::Instant => text
                        .map(DateTime::parse_from_rfc3339)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .map(|date| date.with_timezone(&Utc))
                        .into(),
                    FieldType::Float => data.get(name).and_then(serde_json::Value::as_f64).into(),
                    FieldType::Date => text
                        .map(str::parse::<NaiveDate>)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .into(),
                    FieldType::Time => text
                        .map(str::parse::<NaiveTime>)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .into(),
                    FieldType::LocalDatetime => text
                        .map(str::parse::<NaiveDateTime>)
                        .transpose()
                        .map_err(|_| StorageError::Backend)?
                        .into(),
                    FieldType::Object | FieldType::List | FieldType::RecordRef => data
                        .get(name)
                        .filter(|value| !value.is_null())
                        .cloned()
                        .into(),
                };
                Ok((Alias::new(format!("f_{name}")), value))
            })
            .collect()
    }

    async fn insert(
        &mut self,
        data: &Data,
        provider_key: Option<String>,
        provider_revision: Option<i64>,
    ) -> Result<Receipt> {
        self.insert_at(Uuid::new_v4(), data, provider_key, provider_revision)
            .await
    }

    async fn insert_at(
        &mut self,
        id: Uuid,
        data: &Data,
        provider_key: Option<String>,
        provider_revision: Option<i64>,
    ) -> Result<Receipt> {
        let receipt = self.receipt(id, 1);
        let mut values = vec![
            (Alias::new("id"), receipt.source.record_id.into()),
            (Alias::new("tenant_id"), self.scope.tenant.into()),
            (Alias::new("instance_id"), self.scope.instance.into()),
            (Alias::new("revision"), receipt.revision.into()),
            (Alias::new("provider_key"), provider_key.into()),
            (Alias::new("provider_revision"), provider_revision.into()),
        ];
        values.extend(self.columns_and_values(data)?);
        let (columns, values): (Vec<_>, Vec<_>) = values.into_iter().unzip();
        let query = Query::insert()
            .into_table(self.table())
            .columns(columns)
            .values(values.into_iter().map(Into::into))
            .map_err(|_| StorageError::Backend)?
            .to_owned();
        self.tx
            .execute(DbBackend::Postgres.build(&query))
            .await
            .map_err(backend)?;
        self.change(&receipt, ChangeKind::Created).await?;
        Ok(receipt)
    }

    async fn mutate(
        &mut self,
        stored: &Stored,
        data: Option<&Data>,
        provider_revision: Option<i64>,
        delete: bool,
    ) -> Result<Receipt> {
        let original = &stored.record.receipt;
        let changed = delete || data.is_some_and(|data| data != &stored.record.data);
        if !changed && provider_revision == stored.provider_revision {
            return Ok(original.clone());
        }
        let mut query = Query::update();
        query
            .table(self.table())
            .and_where(Expr::col(Alias::new("id")).eq(original.source.record_id))
            .and_where(Expr::col(Alias::new("tenant_id")).eq(self.scope.tenant))
            .and_where(Expr::col(Alias::new("instance_id")).eq(self.scope.instance));
        if provider_revision != stored.provider_revision {
            query.value(Alias::new("provider_revision"), provider_revision);
        }
        let mut receipt = original.clone();
        if changed {
            receipt.revision = receipt
                .revision
                .checked_add(1)
                .ok_or(StorageError::Backend)?;
            query.value(Alias::new("revision"), receipt.revision).value(
                Alias::new("updated_at"),
                Expr::cust("statement_timestamp()"),
            );
            if delete {
                // Keep the revision tombstone, discard the private inline content.
                if self.scope.module == crate::connections::blueprints::MODULE
                    && self.resource.resource.name == "sheets"
                {
                    query
                        .value(Alias::new("f_snapshot"), "")
                        .value(Alias::new("f_sources"), Option::<serde_json::Value>::None)
                        .value(Alias::new("f_title"), "");
                }
                if self.scope.module == crate::connections::memory::MODULE
                    && self.resource.resource.name == crate::connections::memory::ITEMS
                {
                    query.value(Alias::new("f_sealed"), "");
                }
                query.value(
                    Alias::new("deleted_at"),
                    Expr::cust("statement_timestamp()"),
                );
            } else if let Some(data) = data {
                for (col, value) in self.columns_and_values(data)? {
                    query.value(col, value);
                }
            }
        }
        let written = self
            .tx
            .execute(DbBackend::Postgres.build(&query))
            .await
            .map_err(backend)?;
        if written.rows_affected() != 1 {
            return Err(StorageError::Conflict);
        }
        if changed {
            self.change(
                &receipt,
                if delete {
                    ChangeKind::Deleted
                } else {
                    ChangeKind::Updated
                },
            )
            .await?;
        }
        Ok(receipt)
    }

    async fn change(&mut self, receipt: &Receipt, kind: ChangeKind) -> Result<()> {
        self.scope
            .record_change(&self.tx, &self.resource, receipt, kind)
            .await?;
        self.changed = true;
        Ok(())
    }

    async fn commit_write(self) -> Result<()> {
        self.tx.commit().await.map_err(backend)?;
        // A private capture must not surface as a dated event in Connections.
        if self.changed && self.scope.module != crate::kram::MODULE {
            self.scope.activity.publish(
                self.scope.tenant,
                Activity::CanvasActivity {
                    id: Uuid::new_v4(),
                    edge_id: crate::policy::storage_edge_id(
                        self.scope.instance,
                        &self.resource.resource.name,
                    ),
                    instance_id: self.scope.instance,
                    from: self.scope.module.clone(),
                    to: "database",
                    operation: match self.operation {
                        Operation::Delete => "storage.delete",
                        _ => "storage.write",
                    },
                    count: 1,
                },
            );
            if self.operation == Operation::Write
                && let Some((module, capability)) = crate::connections::connector_event(
                    &self.scope.module,
                    &self.resource.resource.name,
                    None,
                )
            {
                self.scope.activity.publish(
                    self.scope.tenant,
                    Activity::ConnectorEvent {
                        module,
                        capability,
                        listener: None,
                    },
                );
            }
        }
        Ok(())
    }

    async fn previous(&self, operation: Uuid, fingerprint: &[u8]) -> Result<Option<Receipt>> {
        let row = self
            .tx
            .query_one(stmt(
                "SELECT fingerprint, record_id, revision FROM vox_storage.receipts
             WHERE tenant_id = $1 AND instance_id = $2 AND resource_id = $3 AND operation_id = $4",
                [
                    self.scope.tenant.into(),
                    self.scope.instance.into(),
                    self.resource.id.into(),
                    operation.into(),
                ],
            ))
            .await
            .map_err(backend)?;
        row.map(|row| {
            if column::<Vec<u8>>(&row, "fingerprint")? != fingerprint {
                return Err(StorageError::OperationConflict);
            }
            Ok(self.receipt(column(&row, "record_id")?, column(&row, "revision")?))
        })
        .transpose()
    }

    async fn finish(
        self,
        operation: Uuid,
        fingerprint: Vec<u8>,
        receipt: Receipt,
    ) -> Result<Receipt> {
        self.tx.execute(stmt(
            "INSERT INTO vox_storage.receipts (tenant_id, instance_id, resource_id, operation_id, fingerprint, record_id, revision)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            [self.scope.tenant.into(), self.scope.instance.into(), self.resource.id.into(), operation.into(),
             fingerprint.into(), receipt.source.record_id.into(), receipt.revision.into()],
        )).await.map_err(backend)?;
        self.commit_write().await?;
        Ok(receipt)
    }

    async fn editable(&self, record_id: Uuid, expected: i64) -> Result<Stored> {
        let stored = self
            .find(Expr::col(Alias::new("id")).eq(record_id))
            .await?
            .filter(|stored| !stored.deleted)
            .ok_or(StorageError::NotFound)?;
        if stored.record.receipt.revision != expected {
            return Err(StorageError::Conflict);
        }
        Ok(stored)
    }
}

fn fingerprint(action: &str, id: Option<Uuid>, input: &impl Serialize) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&(action, id, input)).map_err(|_| StorageError::Backend)?;
    Ok(Sha256::digest(bytes).to_vec())
}

impl ScopedStorage {
    pub(crate) async fn create_with_fingerprint(
        &self,
        resource: &str,
        input: Create,
        fingerprint: Vec<u8>,
    ) -> Result<Receipt> {
        let mut store = self.resource(resource, Operation::Write).await?;
        if let Some(receipt) = store.previous(input.operation_id, &fingerprint).await? {
            return Ok(receipt);
        }
        let data = store.validate(input.schema_version, input.data)?;
        let receipt = store.insert(&data, None, None).await?;
        store.finish(input.operation_id, fingerprint, receipt).await
    }
}
#[async_trait::async_trait]
impl Storage for ScopedStorage {
    async fn create(&self, resource: &str, input: Create) -> Result<Receipt> {
        let fingerprint = fingerprint("create", None, &input)?;
        self.create_with_fingerprint(resource, input, fingerprint)
            .await
    }
    async fn get(&self, resource: &str, id: Uuid) -> Result<Option<Record>> {
        let (record, tx) = self.read_bound(resource, id).await?;
        tx.commit().await.map_err(backend)?;
        Ok(record)
    }

    async fn list(&self, resource: &str, cursor: Option<&str>, limit: u32) -> Result<Page> {
        if !(1..=100).contains(&limit) {
            return Err(StorageError::Invalid(
                "page size must be between 1 and 100".into(),
            ));
        }
        let store = self.resource(resource, Operation::Read).await?;
        let mut query = store.select();
        query
            .and_where(Expr::col(Alias::new("deleted_at")).is_null())
            .order_by(Alias::new("id"), Order::Asc)
            .limit(u64::from(limit) + 1);
        if let Some(cursor) = cursor {
            let id = Uuid::parse_str(cursor)
                .map_err(|_| StorageError::Invalid("invalid cursor".into()))?;
            query.and_where(Expr::col(Alias::new("id")).gt(id));
        }
        let (records, has_next) = store.page(query, limit).await?;
        let next_cursor = if has_next {
            records
                .last()
                .map(|record| record.receipt.source.record_id.to_string())
        } else {
            None
        };
        Ok(Page {
            records,
            next_cursor,
        })
    }

    async fn update(&self, resource: &str, id: Uuid, input: Update) -> Result<Receipt> {
        let mut store = self.resource(resource, Operation::Write).await?;
        let fingerprint = fingerprint("update", Some(id), &input)?;
        if let Some(receipt) = store.previous(input.operation_id, &fingerprint).await? {
            return Ok(receipt);
        }
        let data = store.validate(input.schema_version, input.data)?;
        let current = store.editable(id, input.expected_revision).await?;
        let receipt = store
            .mutate(&current, Some(&data), current.provider_revision, false)
            .await?;
        store.finish(input.operation_id, fingerprint, receipt).await
    }

    async fn delete(&self, resource: &str, id: Uuid, input: Delete) -> Result<Receipt> {
        let mut store = self.resource(resource, Operation::Delete).await?;
        let fingerprint = fingerprint("delete", Some(id), &input)?;
        if let Some(receipt) = store.previous(input.operation_id, &fingerprint).await? {
            return Ok(receipt);
        }
        let current = store.editable(id, input.expected_revision).await?;
        let receipt = store
            .mutate(&current, None, current.provider_revision, true)
            .await?;
        store.finish(input.operation_id, fingerprint, receipt).await
    }

    async fn begin_sync(&self) -> Result<i64> {
        let (tx, _) = self.transaction(None, Operation::Write).await?;
        let row = tx
            .query_one(stmt(
                "UPDATE vox_storage.bindings SET sync_fence = sync_fence + 1
             WHERE tenant_id = $1 AND instance_id = $2 RETURNING sync_fence",
                [self.tenant.into(), self.instance.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Denied)?;
        let fence = column(&row, "sync_fence")?;
        tx.commit().await.map_err(backend)?;
        Ok(fence)
    }

    async fn upsert(&self, resource: &str, input: Upsert) -> Result<Upserted> {
        let mut store = self.resource(resource, Operation::Write).await?;
        if !store.resource.resource.provider_keys
            || input.provider_key.trim().is_empty()
            || input.provider_key.len() > 512
            || input.provider_key.contains('\0')
        {
            return Err(StorageError::Invalid(
                "resource requires a valid provider key".into(),
            ));
        }
        let data = store.validate(input.schema_version, input.data)?;
        let version = match input.order {
            SourceOrder::Revision(version) if version >= 0 => Some(version),
            SourceOrder::Fence(fence) if fence > 0 && fence == store.fence => None,
            _ => return Err(StorageError::StaleSync),
        };
        let current = store
            .find(Expr::col(Alias::new("provider_key")).eq(input.provider_key.clone()))
            .await?;
        let result = if let Some(current) = current {
            if current.deleted {
                return Err(StorageError::Deleted);
            }
            let changed = current.record.data != data;
            match (version, current.provider_revision) {
                (Some(next), Some(previous))
                    if next > previous || (next == previous && !changed) => {}
                (None, None) => (),
                _ => return Err(StorageError::StaleSync),
            }
            let receipt = store.mutate(&current, Some(&data), version, false).await?;
            Upserted { receipt, changed }
        } else {
            let receipt = store
                .insert(&data, Some(input.provider_key), version)
                .await?;
            Upserted {
                receipt,
                changed: true,
            }
        };
        store.commit_write().await?;
        Ok(result)
    }
}
