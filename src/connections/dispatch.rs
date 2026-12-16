use super::{ConnectionError, ConnectionService, Provider, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;
use vox_connections::{
    CheckStatus, FunctionOperation, ProjectRecords, ReadRecords, RecordQuery, StatusQuery,
    StorageError, providers::spotify,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountQuery {
    instance_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportInput {
    contents: String,
}

fn input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|_| StorageError::Invalid("invalid connector function arguments".into()).into())
}

impl ConnectionService {
    pub async fn invoke_connector_function(
        self: &Arc<Self>,
        tenant: Uuid,
        provider: Provider,
        function_id: &str,
        arguments: Value,
    ) -> Result<Value> {
        let function = provider
            .functions()
            .into_iter()
            .find(|function| function.id == function_id)
            .ok_or(ConnectionError::NotFound)?;
        if self.provider_availability()[provider.module()] != true
            && !(provider == Provider::PlayStation
                && function.operation == FunctionOperation::Import)
        {
            return Err(ConnectionError::Unavailable);
        }
        match function.operation {
            FunctionOperation::Emit => Err(StorageError::Denied.into()),
            FunctionOperation::Sync => {
                let AccountQuery { instance_id } = input(arguments)?;
                self.connector_scope(tenant, provider, instance_id).await?;
                if provider == Provider::DevRev && function.id == "sync_devrev_tasks" {
                    return Ok(
                        json!({"updated":self.sync_devrev_tasks(tenant,instance_id).await?}),
                    );
                }
                self.start_sync(tenant, instance_id).await?;
                Ok(json!({"accepted": true}))
            }
            FunctionOperation::Import => {
                let ImportInput { contents } = input(arguments)?;
                self.start_import(tenant, provider, contents).await?;
                Ok(json!({"accepted": true}))
            }
            FunctionOperation::Status => {
                let query: StatusQuery = input(arguments)?;
                if let Some(id) = query.instance_id {
                    self.connector_scope(tenant, provider, id).await?;
                }
                let status = provider
                    .spec()
                    .named_function::<CheckStatus>(function.id)?
                    .invoke(&query, || {
                        self.provider_statuses(tenant, provider, query.instance_id)
                    })
                    .await?;
                Ok(json!(status))
            }
            FunctionOperation::Read if provider == Provider::Spotify => {
                let query: spotify::SongRange = input(arguments)?;
                let scope = self
                    .connector_scope(tenant, provider, query.instance_id)
                    .await?;
                let page = provider
                    .spec()
                    .function::<spotify::GetSongsPlayed>()?
                    .invoke(&scope, &query)
                    .await?;
                Ok(
                    json!({"resource": spotify::PLAYBACK, "records": page.records, "next_cursor": page.next_cursor}),
                )
            }
            FunctionOperation::Read | FunctionOperation::Project => {
                let query: RecordQuery = input(arguments)?;
                let scope = self
                    .connector_scope(tenant, provider, query.instance_id)
                    .await?;
                let spec = provider.spec();
                if function.operation == FunctionOperation::Read {
                    let page = spec
                        .named_function::<ReadRecords>(function.id)?
                        .invoke(&scope, &query)
                        .await?;
                    if provider == Provider::DevRev {
                        self.schedule_devrev_tasks(tenant, query.instance_id);
                    }
                    return Ok(json!(page));
                }
                let export = spec
                    .exports
                    .iter()
                    .find(|export| Some(export.id) == function.export_id)
                    .ok_or(ConnectionError::Unavailable)?;
                let page = spec
                    .named_function::<ProjectRecords>(function.id)?
                    .invoke(&scope, export, &query)
                    .await?;
                Ok(json!(page))
            }
        }
    }

    pub(super) async fn connector_scope(
        &self,
        tenant: Uuid,
        provider: Provider,
        instance: Uuid,
    ) -> Result<crate::ScopedStorage> {
        let scope = self
            .storage
            .open(tenant, instance)
            .await
            .map_err(|error| match error {
                StorageError::Denied => ConnectionError::NotFound,
                error => error.into(),
            })?;
        if scope.module != provider.module() {
            return Err(ConnectionError::NotFound);
        }
        Ok(scope)
    }
}
