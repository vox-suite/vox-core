use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Read,
    Write,
    Delete,
    Invoke,
}

#[derive(Clone, Copy)]
enum Purpose {
    ModuleStorage,
    ConnectorSync,
    DispatchModelTools,
}

pub struct Rule {
    purpose: Purpose,
    operations: [bool; 4],
}

#[derive(Serialize)]
pub struct TopologyEdge {
    id: String,
    from: String,
    to: &'static str,
    kind: &'static str,
    operations: Vec<Operation>,
    purpose: &'static str,
    resource: Option<String>,
    instance_id: Option<Uuid>,
}

impl TopologyEdge {
    pub fn agent_dispatch() -> Self {
        let rule = Rule::agent_dispatch();
        Self {
            id: "agent-orchestrator".into(),
            from: "agent".into(),
            to: "orchestrator",
            kind: "invocation",
            operations: rule.operations(),
            purpose: rule.purpose(),
            resource: None,
            instance_id: None,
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
            to: "database",
            kind: "storage",
            operations,
            purpose: rule.purpose(),
            resource: Some(grant.resource),
            instance_id: Some(instance),
        })
    }
}

pub(crate) fn storage_edge_id(instance: Uuid, resource: &str) -> String {
    format!("storage:{instance}:{resource}")
}

impl Rule {
    pub(crate) fn connector_sync() -> Self {
        Self {
            purpose: Purpose::ConnectorSync,
            operations: [true, true, false, false],
        }
    }

    pub fn agent_dispatch() -> Self {
        Self {
            purpose: Purpose::DispatchModelTools,
            operations: [false, false, false, true],
        }
    }

    pub fn allows(&self, operation: Operation) -> bool {
        let valid_purpose = match self.purpose {
            Purpose::ModuleStorage => operation != Operation::Invoke,
            Purpose::ConnectorSync => matches!(operation, Operation::Read | Operation::Write),
            Purpose::DispatchModelTools => operation == Operation::Invoke,
        };
        valid_purpose && self.operations[operation as usize]
    }

    pub fn operations(&self) -> Vec<Operation> {
        [
            Operation::Read,
            Operation::Write,
            Operation::Delete,
            Operation::Invoke,
        ]
        .into_iter()
        .filter(|operation| self.allows(*operation))
        .collect()
    }

    pub fn purpose(&self) -> &'static str {
        match self.purpose {
            Purpose::ModuleStorage => "Manage the module's own records",
            Purpose::ConnectorSync => "Store and retrieve records imported by this connector",
            Purpose::DispatchModelTools => "Dispatch the Vox Agent's registered tool calls",
        }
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
    pub(crate) fn from_rule(resource: &str, rule: &Rule) -> Self {
        Self {
            resource: resource.to_owned(),
            read: rule.allows(Operation::Read),
            write: rule.allows(Operation::Write),
            delete: rule.allows(Operation::Delete),
        }
    }

    pub fn read_write(resource: &str) -> Self {
        Self {
            resource: resource.to_owned(),
            read: true,
            write: true,
            delete: false,
        }
    }

    pub fn rule(&self) -> Rule {
        Rule {
            purpose: Purpose::ModuleStorage,
            operations: [self.read, self.write, self.delete, false],
        }
    }

    pub(crate) fn storage_rule(&self, module: &str) -> Rule {
        let grant = self.rule();
        let Some(provider) = crate::connections::Provider::for_module(module) else {
            return grant;
        };
        let (resource, mut rule) = provider.storage_policy();
        rule.operations = std::array::from_fn(|index| {
            resource == self.resource && rule.operations[index] && grant.operations[index]
        });
        rule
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
        assert!(grant.storage_rule("timeline").allows(Operation::Delete));
        grant.resource = "another_resource".into();
        assert!(grant.storage_rule("spotify").operations().is_empty());
        assert_eq!(Rule::agent_dispatch().operations(), [Operation::Invoke]);
    }
}
