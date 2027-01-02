//! Both resources share a locked binding. The controls revision fences snapshots,
//! including empty resets. The operation receipt commits with the affected rows.
use super::*;
use crate::connections::memory::{CONTROLS, ITEMS, LIMIT, MODULE, Mode, Policy};

pub(crate) struct Store<'a> {
    inner: ResourceTransaction<'a>,
    controls: Option<Stored>,
    other: Option<Registered>,
    mode: Mode,
    erased: u32,
}

impl<'a> Store<'a> {
    pub(crate) async fn open(scope: &'a ScopedStorage, mode: Mode) -> Result<Self> {
        if scope.module != MODULE || mode == Mode::Get {
            return Err(StorageError::Denied);
        }
        let permissions = mode.permissions();
        let items = !matches!(mode, Mode::Access | Mode::Configure);
        let operation = permissions.last().ok_or(StorageError::Denied)?.1;
        let (tx, fence) = scope.transaction_for(&permissions).await?;
        resource_lock(&tx, MODULE, CONTROLS, true).await?;
        let resource = registered(&tx, MODULE, CONTROLS)
            .await?
            .ok_or(StorageError::NotFound)?;
        let mut inner = ResourceTransaction {
            scope,
            tx,
            resource,
            fence,
            changed: false,
            operation,
        };
        let controls = inner
            .find(Expr::col(Alias::new("deleted_at")).is_null())
            .await?;
        let other = if items {
            resource_lock(&inner.tx, MODULE, ITEMS, true).await?;
            let mut item_resource = registered(&inner.tx, MODULE, ITEMS)
                .await?
                .ok_or(StorageError::NotFound)?;
            std::mem::swap(&mut inner.resource, &mut item_resource);
            Some(item_resource)
        } else {
            None
        };
        Ok(Self {
            inner,
            controls,
            other,
            mode,
            erased: 0,
        })
    }

    pub(crate) fn policy(&self) -> Result<Policy> {
        match &self.controls {
            None => Ok(Policy::default()),
            Some(row) => Ok(Policy {
                voice_available: false,
                supports_origin: false,
                generation: row.record.receipt.revision,
                enabled: row.record.data["enabled"]
                    .as_bool()
                    .ok_or(StorageError::Backend)?,
                agent_access: false,
                chat_available: false,
            }),
        }
    }

    pub(crate) async fn previous(&self, id: Uuid, fp: &[u8]) -> Result<Option<Receipt>> {
        // An operation ID cannot be reused across the two resources, either.
        let key = &self.inner;
        let resource = if matches!(self.mode, Mode::Reset | Mode::Rate) {
            self.other.as_ref().ok_or(StorageError::Denied)?
        } else {
            &key.resource
        };
        let row = key
            .tx
            .query_one(stmt(
                "SELECT resource_id, fingerprint, record_id, revision FROM vox_storage.receipts
             WHERE tenant_id=$1 AND instance_id=$2 AND operation_id=$3",
                [
                    key.scope.tenant.into(),
                    key.scope.instance.into(),
                    id.into(),
                ],
            ))
            .await
            .map_err(backend)?;
        row.map(|r| {
            if column::<Uuid>(&r, "resource_id")? != resource.id
                || column::<Vec<u8>>(&r, "fingerprint")? != fp
            {
                return Err(StorageError::OperationConflict);
            }
            Ok(Receipt {
                source: SourceRef {
                    instance_id: key.scope.instance,
                    resource: resource.resource.name.clone(),
                    record_id: column(&r, "record_id")?,
                },
                revision: column(&r, "revision")?,
            })
        })
        .transpose()
    }
    pub(crate) async fn items(&self) -> Result<Vec<Record>> {
        if self.other.is_none() {
            return Err(StorageError::Denied);
        }
        let query = self
            .inner
            .select()
            .and_where(Expr::col(Alias::new("deleted_at")).is_null())
            .order_by(Alias::new("id"), Order::Asc)
            .limit((LIMIT + 1) as u64)
            .to_owned();
        let rows = self
            .inner
            .tx
            .query_all(DbBackend::Postgres.build(&query))
            .await
            .map_err(backend)?;
        if rows.len() > LIMIT {
            return Err(StorageError::Backend);
        }
        rows.into_iter()
            .map(|r| Ok(self.inner.decode(r)?.record))
            .collect()
    }
    pub(crate) async fn save(
        &mut self,
        id: Uuid,
        revision: Option<i64>,
        sealed: String,
    ) -> Result<Receipt> {
        if self.mode != Mode::Save {
            return Err(StorageError::Denied);
        }
        let store = &mut self.inner;
        let data = store.validate(1, Data::from_iter([("sealed".into(), sealed.into())]))?;
        if let Some(rev) = revision {
            let previous = store.editable(id, rev).await?;
            store.mutate(&previous, Some(&data), None, false).await
        } else {
            store.insert_at(id, &data, None, None).await
        }
    }
    pub(crate) async fn forget(&mut self, id: Uuid, revision: i64) -> Result<Receipt> {
        if self.mode != Mode::Forget {
            return Err(StorageError::Denied);
        }
        let previous = self.inner.editable(id, revision).await?;
        self.inner.mutate(&previous, None, None, true).await
    }
    pub(crate) async fn reset(&mut self, count: usize) -> Result<()> {
        if self.mode != Mode::Reset {
            return Err(StorageError::Denied);
        }
        let items = self.items().await?;
        if items.len() != count {
            return Err(StorageError::Conflict);
        }
        self.erased = items.len() as u32;
        for record in items {
            let stored = Stored {
                record,
                deleted: false,
                provider_revision: None,
            };
            self.inner.mutate(&stored, None, None, true).await?;
        }
        Ok(())
    }
    pub(crate) async fn close(self) -> Result<()> {
        self.inner.tx.commit().await.map_err(backend)
    }
    // Serialize feedback with the same binding lock used for owner writes.
    // Store only the standard keyed operation receipt, never change policy.
    pub(crate) async fn rate(
        mut self,
        id: Uuid,
        fp: Vec<u8>,
        generation: i64,
        until: i64,
    ) -> Result<bool> {
        let policy = self.policy()?;
        if self.mode != Mode::Rate
            || !policy.enabled
            || policy.generation != generation
            || chrono::Utc::now().timestamp_millis() >= until
        {
            return Err(StorageError::Conflict);
        }
        if self.previous(id, &fp).await?.is_some() {
            self.close().await?;
            return Ok(false);
        }
        let controls = self.controls.ok_or(StorageError::Denied)?.record.receipt;
        self.inner.resource = self.other.take().ok_or(StorageError::Denied)?;
        self.inner.finish(id, fp, controls).await?;
        Ok(true)
    }

    pub(crate) async fn commit(
        mut self,
        enabled: bool,
        operation: Uuid,
        fp: Vec<u8>,
        item: Option<Receipt>,
    ) -> Result<Receipt> {
        if matches!(self.mode, Mode::Access | Mode::List | Mode::Rate) {
            return Err(StorageError::Denied);
        }
        let mut store = self.inner;
        if let Some(other) = &mut self.other {
            std::mem::swap(&mut store.resource, other)
        }
        let data = store.validate(
            1,
            Data::from_iter([
                ("enabled".into(), enabled.into()),
                ("change_id".into(), operation.to_string().into()),
            ]),
        )?;
        let controls = match self.controls {
            None => store.insert(&data, None, None).await?,
            Some(previous) => store.mutate(&previous, Some(&data), None, false).await?,
        };
        if self.mode == Mode::Reset {
            let scope = store.scope;
            store.operation = Operation::Write;
            let receipt = store.finish(operation, fp, controls).await?;
            if self.erased > 0 {
                scope.activity.publish(
                    scope.tenant,
                    Activity::CanvasActivity {
                        id: Uuid::new_v4(),
                        edge_id: crate::policy::storage_edge_id(scope.instance, ITEMS),
                        instance_id: scope.instance,
                        from: MODULE.into(),
                        to: "database",
                        operation: "storage.delete",
                        count: self.erased,
                    },
                );
            }
            return Ok(receipt);
        }
        if let Some(other) = self.other {
            store.resource = other
        }
        store.finish(operation, fp, item.unwrap_or(controls)).await
    }
}
