use std::collections::HashMap;

use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vox_connections::{FunctionOperation, ModelAccess, StorageError};

use super::{ConnectionService, Provider, Result};

/// A tenant may narrow the agent access declared by installed code.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorContract {
    pub orchestrator: Vec<String>,
    pub sync_to_database: bool,
}

impl ConnectorContract {
    pub fn defaults(provider: Provider) -> Self {
        Self {
            sync_to_database: provider
                .functions()
                .iter()
                .any(|f| f.operation == FunctionOperation::Sync),
            orchestrator: provider
                .functions()
                .into_iter()
                .filter(|function| function.model_access != ModelAccess::None)
                .map(|function| function.id.to_owned())
                .collect(),
        }
    }
}

impl ConnectionService {
    pub async fn connector_contracts(
        &self,
        tenant: Uuid,
    ) -> Result<HashMap<String, ConnectorContract>> {
        self.storage
            .admin
            .query_all(crate::stmt(
                "SELECT module, contract FROM vox_connectors.module_contracts WHERE tenant_id = $1",
                [tenant.into()],
            ))
            .await
            .map_err(crate::backend)?
            .into_iter()
            .map(|row| {
                let module = crate::column(&row, "module")?;
                let value: Value = crate::column(&row, "contract")?;
                let contract = serde_json::from_value(value).map_err(|_| StorageError::Backend)?;
                Ok((module, contract))
            })
            .collect()
    }

    pub async fn save_connector_contract(
        &self,
        tenant: Uuid,
        provider: Provider,
        mut contract: ConnectorContract,
    ) -> Result<()> {
        let allowed = ConnectorContract::defaults(provider);
        if (contract.sync_to_database && !allowed.sync_to_database)
            || contract.orchestrator.len() > allowed.orchestrator.len()
            || !contract
                .orchestrator
                .iter()
                .all(|id| allowed.orchestrator.contains(id))
        {
            return Err(StorageError::Denied.into());
        }
        contract.orchestrator.sort_unstable();
        contract.orchestrator.dedup();
        self.storage
            .admin
            .execute(crate::stmt(
                "INSERT INTO vox_connectors.module_contracts (tenant_id, module, contract)
             VALUES ($1, $2, $3) ON CONFLICT (tenant_id, module)
             DO UPDATE SET contract = EXCLUDED.contract",
                [
                    tenant.into(),
                    provider.module().into(),
                    json!(contract).into(),
                ],
            ))
            .await
            .map_err(crate::backend)?;
        self.storage
            .activity
            .publish(tenant, crate::activity::Activity::ConnectorStatus);
        Ok(())
    }
}
