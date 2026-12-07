use std::{future::Future, pin::Pin};

use sea_orm::{ConnectionTrait, QueryResult, TransactionTrait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{ACTIVITY_SCHEMA, Data, Export, Input, Result, StorageError};

use crate::{
    Grant, StorageHost, backend, column, modules,
    policy::{Operation, TopologyEdge},
    stmt,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    module: String,
    instance_id: Uuid,
    export: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRequest {
    source: Source,
    target_module: String,
    input: String,
}

#[derive(Serialize)]
pub struct ModuleLink {
    pub id: Uuid,
    #[serde(flatten)]
    request: LinkRequest,
}

pub(crate) struct Projection<'a> {
    pub tenant: Uuid,
    pub link_id: Uuid,
    pub source_module: &'a str,
    pub receipt: &'a vox_connections::Receipt,
    pub data: Data,
}

type Receiver = for<'a> fn(
    &'a StorageHost,
    Projection<'a>,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

struct InputBinding {
    module: &'static str,
    input: &'static str,
    schema: &'static str,
    project: Receiver,
}

const RECEIVERS: &[InputBinding] = &[InputBinding {
    module: crate::timeline::MODULE,
    input: crate::timeline::INPUT,
    schema: ACTIVITY_SCHEMA,
    project: |host, data| {
        Box::pin(async move {
            crate::timeline::Timeline::new(host)
                .receive_activity(data)
                .await
        })
    },
}];

impl LinkRequest {
    fn contract(&self) -> Result<(&'static Export, &'static Input, &'static InputBinding)> {
        // An input declaration only becomes callable through a registered host receiver.
        if self.source.module == self.target_module {
            return Err(StorageError::Denied);
        }
        let source = modules::spec(&self.source.module).ok_or(StorageError::NotFound)?;
        let target = modules::spec(&self.target_module).ok_or(StorageError::NotFound)?;
        let export = source
            .exports
            .iter()
            .find(|export| export.id == self.source.export)
            .ok_or(StorageError::NotFound)?;
        let input = target
            .inputs
            .iter()
            .find(|input| input.id == self.input && input.schema == export.schema)
            .ok_or(StorageError::Denied)?;
        let binding = RECEIVERS
            .iter()
            .find(|binding| {
                binding.module == target.id
                    && binding.input == input.id
                    && binding.schema == export.schema
            })
            .ok_or(StorageError::Denied)?;
        Ok((export, input, binding))
    }
}

fn link_row(row: &QueryResult) -> Result<ModuleLink> {
    Ok(ModuleLink {
        id: column(row, "id")?,
        request: LinkRequest {
            source: Source {
                module: column(row, "source_module")?,
                instance_id: column(row, "source_instance")?,
                export: column(row, "source_export")?,
            },
            target_module: column(row, "target_module")?,
            input: column(row, "target_input")?,
        },
    })
}

pub struct ModuleLinks<'a>(pub(crate) &'a StorageHost);

impl ModuleLinks<'_> {
    pub async fn list(&self, tenant: Uuid) -> Result<Vec<ModuleLink>> {
        let rows = self.0.admin.query_all(stmt(
            "SELECT l.*, b.grants FROM vox_storage.module_links l JOIN vox_storage.bindings b
             ON b.tenant_id = l.tenant_id AND b.instance_id = l.source_instance AND b.module = l.source_module
             WHERE l.tenant_id = $1 AND b.active ORDER BY l.created_at, l.id",
            [tenant.into()],
        )).await.map_err(backend)?;
        let mut links = Vec::new();
        for row in rows {
            let link = link_row(&row)?;
            let Ok((export, _, _)) = link.request.contract() else {
                continue;
            };
            let grants: Vec<Grant> = serde_json::from_value(column(&row, "grants")?)
                .map_err(|_| StorageError::Backend)?;
            if grants.iter().any(|grant| {
                grant.resource == export.resource
                    && grant
                        .storage_rule(&link.request.source.module)
                        .allows(Operation::Read)
            }) {
                links.push(link);
            }
        }
        Ok(links)
    }

    pub fn edges(links: &[ModuleLink]) -> Vec<TopologyEdge> {
        links
            .iter()
            .flat_map(|link| {
                let Ok((export, input, binding)) = link.request.contract() else {
                    return [None, None];
                };
                let read = TopologyEdge::source_read(
                    link.id,
                    link.request.source.module.clone(),
                    binding.module,
                    link.request.source.instance_id,
                    export,
                    input,
                );
                let delivery = crate::connections::connector_event(
                    &link.request.source.module,
                    &export.resource,
                    Some(export.id),
                )
                .map(|(module, capability)| {
                    TopologyEdge::event_delivery(
                        link.id,
                        binding.module,
                        link.request.source.instance_id,
                        module,
                        capability,
                        &export.resource,
                    )
                });
                [Some(read), delivery]
            })
            .flatten()
            .collect()
    }

    pub async fn create(&self, tenant: Uuid, request: LinkRequest) -> Result<ModuleLink> {
        let (export, _, _) = request.contract()?;
        let scope = self.0.open(tenant, request.source.instance_id).await?;
        if scope.module != request.source.module {
            return Err(StorageError::Denied);
        }
        let (authorization, _) = scope
            .transaction(Some(&export.resource), Operation::Read)
            .await?;
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.execute(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            [format!("module-links:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        let reachable = tx.query_one(stmt(
            "WITH RECURSIVE downstream(module) AS (
                 SELECT $2::text UNION
                 SELECT l.target_module FROM vox_storage.module_links l
                 JOIN downstream d ON d.module = l.source_module
                 JOIN vox_storage.bindings b ON b.tenant_id = l.tenant_id AND b.instance_id = l.source_instance AND b.active
                 WHERE l.tenant_id = $1
             ) SELECT EXISTS(SELECT 1 FROM downstream WHERE module = $3) AS reachable",
            [tenant.into(), request.target_module.clone().into(), request.source.module.clone().into()],
        )).await.map_err(backend)?.ok_or(StorageError::Backend)?;
        if column::<bool>(&reachable, "reachable")? {
            return Err(StorageError::Denied);
        }
        let row = tx.query_one(stmt(
            "INSERT INTO vox_storage.module_links (id, tenant_id, source_instance, source_module, source_export, target_module, target_input, source_resource)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT (tenant_id, source_instance, source_export, target_module, target_input)
             DO UPDATE SET source_resource = EXCLUDED.source_resource RETURNING id",

            [Uuid::new_v4().into(), tenant.into(), request.source.instance_id.into(), request.source.module.clone().into(),
             request.source.export.clone().into(), request.target_module.clone().into(), request.input.clone().into(), export.resource.clone().into()],
        )).await.map_err(backend)?.ok_or(StorageError::Backend)?;
        let id: Uuid = column(&row, "id")?;
        tx.execute(stmt(
            "INSERT INTO vox_storage.module_deliveries (link_id, change_id)
             SELECT l.id, c.id FROM vox_storage.module_links l
             JOIN vox_storage.changes c ON (c.tenant_id, c.instance_id) = (l.tenant_id, l.source_instance)
             JOIN vox_storage.resources r ON r.id = c.resource_id
             WHERE l.id = $1 AND r.module = l.source_module AND r.name = l.source_resource
             ON CONFLICT DO NOTHING",
            [id.into()],
        )).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        authorization.commit().await.map_err(backend)?;
        self.0
            .activity
            .publish(tenant, crate::activity::Activity::ConnectorStatus);
        Ok(ModuleLink { id, request })
    }

    pub async fn delete(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        let tx = self.0.admin.begin().await.map_err(backend)?;
        // The binding lock serializes detach with source writes and in-flight projection.
        tx.query_one(stmt(
            "SELECT b.instance_id FROM vox_storage.module_links l
             JOIN vox_storage.bindings b ON b.tenant_id = l.tenant_id AND b.instance_id = l.source_instance
             WHERE l.tenant_id = $1 AND l.id = $2 FOR UPDATE OF b",
            [tenant.into(), id.into()],
        )).await.map_err(backend)?.ok_or(StorageError::NotFound)?;
        let result = tx
            .execute(stmt(
                "DELETE FROM vox_storage.module_links WHERE tenant_id = $1 AND id = $2",
                [tenant.into(), id.into()],
            ))
            .await
            .map_err(backend)?;
        if result.rows_affected() == 0 {
            return Err(StorageError::NotFound);
        }
        tx.commit().await.map_err(backend)?;
        self.0
            .activity
            .publish(tenant, crate::activity::Activity::ConnectorStatus);
        Ok(())
    }

    pub async fn timeline_inputs(&self, tenant: Uuid) -> Result<Vec<Uuid>> {
        Ok(self
            .list(tenant)
            .await?
            .into_iter()
            .filter(|link| link.request.target_module == crate::timeline::MODULE)
            .map(|link| link.id)
            .collect())
    }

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
        let (record, authorization) = scoped.read_bound(&resource, record_id).await?;
        let active = authorization
            .query_one(stmt(
                "SELECT id FROM vox_storage.module_links WHERE id = $1 AND tenant_id = $2",
                [link.id.into(), tenant.into()],
            ))
            .await
            .map_err(backend)?;
        let (Some(record), Some(_)) = (record, active) else {
            return Ok(());
        };
        let Some(data) = export.project(&record.data) else {
            return Ok(());
        };
        (receiver.project)(
            self.0,
            Projection {
                tenant,
                link_id: link.id,
                source_module: &link.request.source.module,
                receipt: &record.receipt,
                data,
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
