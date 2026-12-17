use std::future::Future;

use sea_orm::{ConnectionTrait, DatabaseTransaction};
use uuid::Uuid;
use vox_connections::{ActivityChange, Export, Record, Result, StorageError};

use super::{ModuleLink, ModuleLinks, Projection, link_row};
use crate::{ScopedStorage, backend, column, modules, stmt};

async fn read_export<G, F>(
    module: &str,
    export: &Export,
    read: impl FnOnce() -> F,
) -> Result<(Option<ActivityChange>, G)>
where
    F: Future<Output = Result<(Option<Record>, G)>>,
{
    if module == crate::finance::MODULE
        && export.id == "activity"
        && export.resource == crate::finance::RESOURCE
    {
        modules::spec(module)
            .ok_or(StorageError::NotFound)?
            .function::<crate::finance::Emit>()?;
        let (record, guard) = read().await?;
        return Ok((record.map(crate::finance::project).transpose()?, guard));
    }
    if module == crate::meetings::MODULE
        && export.id == crate::meetings::ACTIVITY_EXPORT
        && export.resource == crate::meetings::RESOURCE
    {
        modules::spec(module)
            .ok_or(StorageError::NotFound)?
            .function::<crate::meetings::EmitMeeting>()?;
        let (record, guard) = read().await?;
        return Ok((
            record.map(crate::meetings::project_activity).transpose()?,
            guard,
        ));
    }
    use crate::connections::{Provider, playstation_history, playstation_import};
    let spec = modules::spec(module).ok_or(StorageError::NotFound)?;
    if module == Provider::PlayStation.module() {
        match (export.id, export.resource.as_str()) {
            (playstation_import::EXPORT, playstation_import::RESOURCE) => {
                spec.function::<playstation_import::EmitGameplay>()?;
            }
            (playstation_history::EXPORT, playstation_history::RESOURCE) => {
                spec.function::<playstation_history::EmitPlaytime>()?;
            }
            _ => return spec.activity_function(export)?.invoke(export, read).await,
        }
        let (record, guard) = read().await?;
        let projection = record.and_then(|record| {
            let mut data = export.project(&record.data)?;
            if export.id == playstation_history::EXPORT {
                let seconds: i64 = data.get("duration_seconds")?.as_str()?.parse().ok()?;
                data.insert("duration_seconds".into(), seconds.into());
            }
            Some(ActivityChange::Upsert(vox_connections::ProjectedRecord {
                receipt: record.receipt,
                data,
            }))
        });
        return Ok((projection, guard));
    }
    spec.activity_function(export)?.invoke(export, read).await
}

async fn read_linked_record(
    scoped: &ScopedStorage,
    resource: &str,
    record_id: Uuid,
    link_id: Uuid,
) -> Result<(Option<Record>, DatabaseTransaction)> {
    let (record, authorization) = scoped.read_bound(resource, record_id).await?;
    let active = authorization
        .query_one(stmt(
            "SELECT id FROM vox_storage.module_links WHERE id = $1 AND tenant_id = $2",
            [link_id.into(), scoped.tenant.into()],
        ))
        .await
        .map_err(backend)?;
    Ok((record.filter(|_| active.is_some()), authorization))
}

impl ModuleLinks<'_> {
    pub(crate) async fn deliver(&self) -> Result<()> {
        let jobs = self.0.admin.query_all(stmt(
            "SELECT l.*, c.id AS change_id, c.record_id, r.name AS resource
             FROM vox_storage.module_deliveries d JOIN vox_storage.module_links l ON l.id = d.link_id
             JOIN vox_storage.bindings b ON b.instance_id = l.source_instance AND b.tenant_id = l.tenant_id AND b.active
             JOIN vox_storage.changes c ON c.id = d.change_id
             JOIN vox_storage.resources r ON r.id = c.resource_id
             WHERE NOT d.delivered AND d.retry_at <= now()
             ORDER BY d.retry_at, d.change_id, d.link_id LIMIT 100",
            [],
        )).await.map_err(backend)?;
        for job in jobs {
            let tenant: Uuid = column(&job, "tenant_id")?;
            let link = link_row(&job)?;
            let change: Uuid = column(&job, "change_id")?;
            let result = self
                .deliver_one(
                    tenant,
                    &link,
                    column(&job, "resource")?,
                    column(&job, "record_id")?,
                )
                .await;
            if let Err(error) = &result {
                tracing::warn!(?error, link = %link.id, "Module projection will retry");
            }
            self.0
                .admin
                .execute(stmt(
                    "UPDATE vox_storage.module_deliveries
                 SET delivered = delivered OR $3, retry_at = now() + interval '1 minute'
                 WHERE link_id = $1 AND change_id = $2",
                    [link.id.into(), change.into(), result.is_ok().into()],
                ))
                .await
                .map_err(backend)?;
        }
        Ok(())
    }

    async fn deliver_one(
        &self,
        tenant: Uuid,
        link: &ModuleLink,
        resource: String,
        record_id: Uuid,
    ) -> Result<()> {
        let Ok((export, _, receiver)) = link.request.contract() else {
            return Ok(());
        };
        if export.resource != resource {
            return Ok(());
        }
        let scoped = self.0.open(tenant, link.request.source.instance_id).await?;
        if scoped.module != link.request.source.module {
            return Err(StorageError::Denied);
        }
        let (projection, authorization) = read_export(&scoped.module, export, || {
            read_linked_record(&scoped, &resource, record_id, link.id)
        })
        .await?;
        let Some(projection) = projection else {
            return Ok(());
        };
        (receiver.project)(
            self.0,
            Projection {
                tenant,
                link_id: link.id,
                source_module: &link.request.source.module,
                change: projection,
            },
        )
        .await?;
        authorization.commit().await.map_err(backend)?;
        if let Some((module, capability)) = crate::connections::connector_event(
            &link.request.source.module,
            &resource,
            Some(export.id),
        ) {
            self.0.activity.publish(
                tenant,
                crate::activity::Activity::ConnectorEvent {
                    module,
                    capability,
                    listener: Some(receiver.module),
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "delivery_test.rs"]
mod tests;
