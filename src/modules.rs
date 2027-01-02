use std::{collections::HashSet, sync::LazyLock};

use vox_connections::{
    ACTIVITY_SCHEMA, Export, Input, Manifest, ModuleKind, ModuleSpec, ServiceAccess,
    ServiceOperation, Setup, Slot, StorageAccess,
};

use crate::connections::Provider;

static CATALOG: LazyLock<Vec<ModuleSpec>> = LazyLock::new(|| {
    let service = |id: &str, label, description| {
        ModuleSpec::new(
            Manifest {
                module: id.into(),
                resources: vec![],
            },
            label,
            description,
            ModuleKind::Core,
        )
    };
    let mut agent = service(
        "agent",
        "Vox Agent",
        "Requests tool calls through the Orchestrator",
    );
    agent.setup = Some(Setup {
        kind: "chat",
        ..Setup::OAUTH
    });
    agent.service_access.push(ServiceAccess {
        target: "agent_identity",
        operation: ServiceOperation::Invoke,
        purpose: "Load the agent identity for this conversation",
    });
    agent.service_access.push(ServiceAccess {
        target: "orchestrator",
        operation: ServiceOperation::Invoke,
        purpose: "Dispatch registered agent tools",
    });
    let mut orchestrator = service(
        "orchestrator",
        "Orchestrator",
        "Routes authorized tools and model requests",
    );
    orchestrator.service_access.push(ServiceAccess {
        target: "model",
        operation: ServiceOperation::Invoke,
        purpose: "Generate the next step of an authorized turn",
    });
    let mut timeline = ModuleSpec::new(
        crate::timeline::manifest(),
        "Timeline",
        "Dated activity and user-created entries",
        ModuleKind::Module,
    );
    timeline.storage.push(StorageAccess {
        resource: "events".into(),
        read: true,
        write: true,
        delete: true,
        purpose: "Store and manage user-owned Timeline entries",
    });
    timeline.inputs.push(Input {
        id: "activity",
        schema: ACTIVITY_SCHEMA,
        purpose: "Show selected source activity on Timeline",
    });
    timeline.exports.push(Export {
        id: "entries",
        resource: "events".into(),
        schema: "timeline.entries.v1",
        fields: vec!["title", "occurred_at"],
        purpose: "Read an explicitly shared Timeline display projection",
        activity: None,
    });
    timeline.slots = vec![
        Slot {
            id: "summary",
            capacity: 1,
        },
        Slot {
            id: "detail",
            capacity: 1,
        },
    ];
    let mut specs = vec![
        agent,
        service(
            "agent_identity",
            "Agent Identity",
            "Choose the agent name, persona, and speaking voice",
        ),
        orchestrator,
        service("model", "Model", "Completes bounded agent turns"),
        service(
            "database",
            "Database",
            "Owns the Supabase connection and supplies tenant-scoped storage to modules",
        ),
        timeline,
        crate::connections::fold::spec(),
        crate::finance::spec(),
        crate::meetings::spec(),
        crate::tasks::spec(),
        crate::connections::memory::spec(),
        crate::kram::spec(),
        crate::connections::blueprints::spec(),
        crate::home::spec(),
    ];
    specs.extend(Provider::ALL.map(Provider::module_spec));
    let mut module_ids = HashSet::new();
    for spec in &specs {
        assert!(
            module_ids.insert(spec.id.as_str()),
            "duplicate module {}",
            spec.id
        );
        spec.validate()
            .unwrap_or_else(|error| panic!("invalid module {}: {error}", spec.id));
    }
    specs
});

pub fn catalog() -> &'static [ModuleSpec] {
    &CATALOG
}

pub fn spec(id: &str) -> Option<&'static ModuleSpec> {
    catalog().iter().find(|module| module.id == id)
}

pub fn module_catalog(
    providers: serde_json::Value,
    agent_enabled: bool,
    timeline_instance: uuid::Uuid,
) -> (Vec<serde_json::Value>, Vec<crate::policy::TopologyEdge>) {
    use crate::policy::{Rule, TopologyEdge};
    use serde_json::Value;
    let enabled = |spec: &ModuleSpec| match spec.kind {
        ModuleKind::Connector => {
            spec.id == Provider::PlayStation.module()
                || providers[&spec.id].as_bool().unwrap_or(false)
        }
        _ if matches!(spec.id.as_str(), "agent" | "orchestrator" | "model") => agent_enabled,
        _ => true,
    };
    let mut edges = Vec::new();
    let descriptors = catalog()
        .iter()
        .filter(|spec| spec.id != crate::connections::memory::MODULE || providers["memory"] == true)
        .map(|spec| {
            if enabled(spec)
                && (spec.id != crate::connections::fold::MODULE
                    || providers["fold_connected"] == true)
            {
                for access in &spec.service_access {
                    if crate::modules::spec(access.target).is_some_and(enabled)
                        && let Some(rule) = Rule::service(&spec.id, access.target)
                    {
                        edges.push(TopologyEdge::service(&spec.id, access.target, rule));
                    }
                }
            }
            let mut value = serde_json::to_value(spec).expect("module catalog is serializable");
            value["available"] = enabled(spec).into();
            value["capabilities"] = if let Some(provider) = Provider::for_module(&spec.id) {
                if enabled(spec) {
                    edges.push(TopologyEdge::module_functions(provider.module()));
                }
                let mut functions = provider.functions();
                if provider == Provider::PlayStation {
                    use crate::connections::playstation_import::{EXPORT, EmitGameplay};
                    use vox_connections::{FunctionOperation, ModuleFunction};
                    if providers[provider.module()] != true {
                        value["setup"] = Value::Null;
                        functions.retain(|function| {
                            matches!(
                                function.operation,
                                FunctionOperation::Import | FunctionOperation::Emit
                            ) && function.resource
                                == Some(crate::connections::playstation_import::RESOURCE)
                        });
                    }
                    if let Some(emit) = functions
                        .iter_mut()
                        .find(|f| f.id == EmitGameplay::FUNCTION.id)
                    {
                        emit.event_export = Some(EXPORT);
                    }
                    use crate::connections::playstation_history::{self, EmitPlaytime};
                    if let Some(emit) = functions
                        .iter_mut()
                        .find(|f| f.id == EmitPlaytime::FUNCTION.id)
                    {
                        emit.event_export = Some(playstation_history::EXPORT);
                    }
                }
                serde_json::to_value(functions).expect("connector functions are serializable")
            } else if spec.id == crate::timeline::MODULE {
                edges.push(TopologyEdge::module_functions(crate::timeline::MODULE));
                crate::timeline::capabilities()
            } else if matches!(
                spec.id.as_str(),
                crate::tasks::MODULE
                    | crate::connections::memory::MODULE
                    | crate::kram::MODULE
                    | crate::connections::blueprints::MODULE
                    | crate::home::MODULE
                    | crate::connections::fold::MODULE
            ) {
                serde_json::json!(spec.functions)
            } else if spec.id == crate::finance::MODULE {
                let mut functions = serde_json::json!(spec.functions);
                functions[0]["event_export"] = "activity".into();
                functions
            } else if spec.id == crate::meetings::MODULE {
                use vox_connections::ModuleFunction;
                let mut functions = serde_json::to_value(spec.functions)
                    .expect("meeting functions are serializable");
                if let Some(function) = functions.as_array_mut().and_then(|functions| {
                    functions.iter_mut().find(|function| {
                        function["id"] == crate::meetings::EmitMeeting::FUNCTION.id
                    })
                }) {
                    function["event_export"] = crate::meetings::ACTIVITY_EXPORT.into();
                }
                functions
            } else {
                crate::agent::capabilities(&spec.id).into()
            };
            if spec.id == "spotify" {
                value["resources"][0]["label"] = "Songs played".into();
                value["resources"][0]["icon"] = "database".into();
            }
            value["instance_id"] = if spec.id == crate::timeline::MODULE {
                timeline_instance.to_string().into()
            } else {
                Value::Null
            };
            value
        })
        .collect();
    (descriptors, edges)
}
