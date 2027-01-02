use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{Export, Input, ServiceOperation, StorageAccess};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Read,
    Write,
    Delete,
    Invoke,
    Publish,
}

pub struct Rule {
    purpose: &'static str,
    operations: [bool; 5],
}

#[derive(Serialize)]
pub struct TopologyEdge {
    id: String,
    from: String,
    to: String,
    kind: &'static str,
    operations: Vec<Operation>,
    purpose: &'static str,
    resource: Option<String>,
    instance_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_capability: Option<&'static str>,
}

impl TopologyEdge {
    pub(crate) fn storage_allows(&self, module: &str, resource: &str, op: Operation) -> bool {
        self.storage_instance(module).is_some()
            && self.resource.as_deref() == Some(resource)
            && self.operations.contains(&op)
    }

    pub(crate) fn restrict_to_cleanup(&mut self, module: &str, resource: &str) {
        if self.storage_instance(module).is_some() && self.resource.as_deref() == Some(resource) {
            self.operations.retain(|op| *op != Operation::Write);
            self.purpose = "Review and erase existing personal memories";
        }
    }

    pub fn storage_instance(&self, module: &str) -> Option<Uuid> {
        self.instance_id
            .filter(|_| self.kind == "storage" && self.from == module)
    }

    pub fn allowed_by_contract(
        &self,
        contracts: &std::collections::HashMap<String, crate::connections::ConnectorContract>,
    ) -> bool {
        if self.from == "orchestrator"
            && self.kind == "invocation"
            && let Some(provider) = crate::connections::Provider::for_module(&self.to)
        {
            return !contracts
                .get(&self.to)
                .cloned()
                .unwrap_or_else(|| crate::connections::ConnectorContract::defaults(provider))
                .orchestrator
                .is_empty();
        }
        true
    }

    pub fn sync_contract_edge(
        &self,
        contracts: &std::collections::HashMap<String, crate::connections::ConnectorContract>,
    ) -> Option<Self> {
        use crate::connections::{ConnectorContract, FunctionOperation, Provider};
        if self.kind != "storage" || !self.operations.contains(&Operation::Write) {
            return None;
        }
        let provider = Provider::for_module(&self.from)?;
        let contract = contracts
            .get(&self.from)
            .cloned()
            .unwrap_or_else(|| ConnectorContract::defaults(provider));
        if !contract.sync_to_database {
            return None;
        }
        let function = provider.functions().into_iter().find(|function| {
            function.operation == FunctionOperation::Sync
                && function.resource == self.resource.as_deref()
        })?;
        Some(Self {
            id: format!("{}:sync", self.id),
            from: self.from.clone(),
            to: self.to.clone(),
            kind: "sync_storage",
            operations: vec![Operation::Write],
            purpose: "Write synchronized records to owned storage",
            resource: self.resource.clone(),
            instance_id: self.instance_id,
            source_capability: Some(function.id),
        })
    }

    pub(crate) fn module_functions(target: &'static str) -> Self {
        Self {
            id: format!("orchestrator-functions-{target}"),
            from: "orchestrator".into(),
            to: target.into(),
            kind: "invocation",
            operations: vec![Operation::Invoke],
            purpose: "Route registered module functions",
            resource: None,
            instance_id: None,
            source_capability: None,
        }
    }

    pub(crate) fn service(from: &str, target: &'static str, rule: Rule) -> Self {
        Self {
            id: format!("{from}-{target}"),
            from: from.into(),
            to: target.into(),
            kind: "invocation",
            operations: rule.operations(),
            purpose: rule.purpose,
            resource: None,
            instance_id: None,
            source_capability: None,
        }
    }

    pub(crate) fn source_read(
        id: Uuid,
        source: String,
        reader: &'static str,
        instance: Uuid,
        export: &Export,
        input: &Input,
    ) -> Self {
        Self {
            id: id.to_string(),
            from: reader.into(),
            to: source,
            kind: "source_read",
            operations: vec![Operation::Read],
            purpose: input.purpose,
            resource: Some(export.resource.clone()),
            instance_id: Some(instance),
            source_capability: None,
        }
    }

    pub(crate) fn event_delivery(
        id: Uuid,
        listener: &'static str,
        instance: Uuid,
        module: &'static str,
        capability: &'static str,
        resource: &str,
    ) -> Self {
        Self {
            id: format!("{id}:event"),
            from: module.into(),
            to: listener.into(),
            kind: "event_delivery",
            operations: vec![Operation::Publish],
            purpose: "Deliver committed record changes",
            resource: Some(resource.into()),
            instance_id: Some(instance),
            source_capability: Some(capability),
        }
    }

    pub(crate) fn storage(module: &str, instance: Uuid, grant: Grant) -> Option<Self> {
        let rule = grant.storage_rule(module);
        let operations = rule.operations();
        if operations.is_empty() {
            return None;
        }
        Some(Self {
            id: storage_edge_id(instance, &grant.resource),
            from: module.into(),
            to: "database".into(),
            kind: "storage",
            operations,
            purpose: rule.purpose,
            resource: Some(grant.resource),
            instance_id: Some(instance),
            source_capability: None,
        })
    }
}

pub(crate) fn storage_edge_id(instance: Uuid, resource: &str) -> String {
    format!("storage:{instance}:{resource}")
}

impl Rule {
    pub fn service(from: &str, target: &str) -> Option<Self> {
        let access = crate::modules::spec(from)?
            .service_access
            .iter()
            .find(|access| access.target == target)?;
        let mut operations = [false; 5];
        match access.operation {
            ServiceOperation::Invoke => operations[Operation::Invoke as usize] = true,
        }
        Some(Self {
            purpose: access.purpose,
            operations,
        })
    }

    pub fn agent_dispatch() -> Self {
        Self::service("agent", "orchestrator").expect("registered agent dispatch")
    }

    pub fn allows(&self, operation: Operation) -> bool {
        self.operations[operation as usize]
    }

    pub fn operations(&self) -> Vec<Operation> {
        [
            Operation::Read,
            Operation::Write,
            Operation::Delete,
            Operation::Invoke,
            Operation::Publish,
        ]
        .into_iter()
        .filter(|operation| self.allows(*operation))
        .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub resource: String,
    pub read: bool,
    pub write: bool,
    #[serde(default)]
    pub delete: bool,
}

impl Grant {
    pub(crate) fn from_access(access: &StorageAccess) -> Self {
        Self {
            resource: access.resource.clone(),
            read: access.read,
            write: access.write,
            delete: access.delete,
        }
    }

    pub fn read_write(resource: &str) -> Self {
        Self {
            resource: resource.into(),
            read: true,
            write: true,
            delete: false,
        }
    }

    pub fn rule(&self) -> Rule {
        Rule {
            purpose: "Manage the module's own records",
            operations: [self.read, self.write, self.delete, false, false],
        }
    }

    pub(crate) fn storage_rule(&self, module: &str) -> Rule {
        let Some(spec) = crate::modules::spec(module) else {
            return self.rule();
        };
        let Some(access) = spec
            .storage
            .iter()
            .find(|access| access.resource == self.resource)
        else {
            return Rule {
                purpose: "",
                operations: [false; 5],
            };
        };
        Rule {
            purpose: access.purpose,
            operations: [
                self.read && access.read,
                self.write && access.write,
                self.delete && access.delete,
                false,
                false,
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_grants_default_to_no_delete_and_connectors_cannot_add_it() {
        let mut grant: Grant = serde_json::from_value(serde_json::json!({
            "resource": "playback", "read": true, "write": true,
        }))
        .unwrap();
        assert_eq!(
            grant.storage_rule("spotify").operations(),
            [Operation::Read, Operation::Write]
        );
        grant.delete = true;
        assert!(!grant.storage_rule("spotify").allows(Operation::Delete));
        assert!(grant.storage_rule("timeline").operations().is_empty());
        grant.resource = "events".into();
        assert!(grant.storage_rule("timeline").allows(Operation::Delete));
        assert_eq!(Rule::agent_dispatch().operations(), [Operation::Invoke]);
        assert!(
            Rule::service("orchestrator", "model")
                .unwrap()
                .allows(Operation::Invoke)
        );
        assert!(Rule::service("agent", "spotify").is_none());
    }
}
