//! Account-scoped inputs for the Home slot. The model only sees projection().
use crate::{
    connections::ConnectionService,
    modules,
    policy::{Operation, Rule},
    tasks::Task,
};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, FunctionOperation, Manifest, ModelAccess, ModuleFunction, ModuleKind,
    ModuleSpec, RegisteredFunction, Result, ServiceAccess, ServiceOperation, Slot, StorageError,
};

pub const MODULE: &str = "home";
pub struct Brief;
impl ModuleFunction for Brief {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "compose_home",
        label: "Compose Home",
        icon: "panels-top-left",
        purpose: "Choose a layout and highlights from today’s activity and the next 24 hours",
        operation: FunctionOperation::Read,
        resource: None,
        input_schema: "home.window.v1",
        output_schema: "home.surface.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
static FUNCTIONS: [RegisteredFunction; 1] = [RegisteredFunction::new(&Brief)];
pub fn spec() -> ModuleSpec {
    let mut node = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![],
        },
        "Home briefing",
        "Selects personal highlights every three hours while Vox is active",
        ModuleKind::Core,
    );
    node.functions = &FUNCTIONS;
    node.slots.push(Slot {
        id: "highlights",
        capacity: 3,
    });
    for (target, purpose) in [
        (
            "timeline",
            "Summarize visible activity and find upcoming events",
        ),
        ("tasks", "Read outstanding deadlines and suggestions"),
        (
            "model",
            "Choose components using aggregate counts and times",
        ),
    ] {
        node.service_access.push(ServiceAccess {
            target,
            operation: ServiceOperation::Invoke,
            purpose,
        });
    }
    node
}

pub(crate) struct Activity {
    pub source: String,
    pub bins: [i64; 6],
    pub seconds: i64,
    pub upcoming: i64,
    pub next_at: Option<DateTime<Utc>>,
    pub next_title: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    Events,
    Minutes,
    Upcoming,
    Next,
    Overdue,
    Suggested,
    Due,
}
#[derive(Serialize, Debug)]
pub struct Fact {
    pub source: &'static str,
    pub measure: Measure,
    pub value: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bins: Option<[i64; 6]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}
impl Fact {
    fn count(source: &'static str, measure: Measure, value: i64) -> Self {
        Self {
            source,
            measure,
            value,
            bins: None,
            at: None,
            title: None,
        }
    }
    fn next(source: &'static str, at: DateTime<Utc>, title: &str) -> Self {
        Self {
            at: Some(at),
            title: Some(title.chars().take(100).collect()),
            ..Self::count(source, Measure::Next, 1)
        }
    }
    pub fn projection(&self) -> Value {
        // No free text, identifiers, raw records, or user-provided module names.
        json!([
            self.source,
            self.measure,
            self.value,
            self.bins,
            self.at.map(|t| t.timestamp() / 60)
        ])
    }
}
fn collect(rows: Vec<Activity>, tasks: Vec<Task>, now: DateTime<Utc>) -> Vec<Fact> {
    let mut facts = vec![];
    let mut due = Vec::new();
    let (mut overdue, mut suggested) = (0, 0);
    for task in tasks {
        match task.state.as_str() {
            "suggested" if task.due > now => suggested += 1,
            "confirmed" if task.due <= now => overdue += 1,
            "confirmed" if task.due < now + Duration::hours(24) => due.push(task),
            _ => {}
        }
    }
    for (measure, value) in [
        (Measure::Overdue, overdue),
        (Measure::Due, due.len() as i64),
        (Measure::Suggested, suggested),
    ] {
        if value > 0 {
            facts.push(Fact::count("tasks", measure, value));
        }
    }
    if let Some(task) = due.iter().min_by_key(|t| t.due) {
        facts.push(Fact::next("tasks", task.due, &task.title));
    }
    for row in rows {
        let Some(module) = modules::spec(&row.source) else {
            continue;
        };
        let source = module.id.as_str();
        let total = row.bins.iter().sum();
        if total > 0 {
            facts.push(Fact {
                bins: Some(row.bins),
                ..Fact::count(source, Measure::Events, total)
            });
        }
        if row.seconds >= 60 {
            facts.push(Fact::count(source, Measure::Minutes, row.seconds / 60));
        }
        if row.upcoming > 1 {
            facts.push(Fact::count(source, Measure::Upcoming, row.upcoming));
        }
        if let (Some(at), Some(title)) = (row.next_at, row.next_title) {
            facts.push(Fact::next(source, at, &title));
        }
    }
    facts
}
pub async fn read(
    service: &ConnectionService,
    tenant: Uuid,
    now: DateTime<Utc>,
    zone: &str,
) -> Result<Vec<Fact>> {
    modules::spec(MODULE)
        .ok_or(StorageError::Denied)?
        .function::<Brief>()?;
    for target in ["timeline", "tasks", "model"] {
        if !Rule::service(MODULE, target).is_some_and(|r| r.allows(Operation::Invoke)) {
            return Err(StorageError::Denied);
        }
    }
    if zone.is_empty()
        || zone.len() > 64
        || !zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-+".contains(&b))
    {
        return Err(StorageError::Invalid("invalid timezone".into()));
    }
    let activity = async {
        let (reader, links) =
            tokio::try_join!(async { service.timeline().reader(tenant).await }, async {
                service.module_links().timeline_inputs(tenant).await
            })?;
        reader.home_activity(&links, now, zone).await
    };
    let tasks = service.tasks();
    let (rows, tasks) = tokio::join!(activity, tasks.list(tenant));
    match (rows, tasks) {
        (Err(e), Err(_)) => Err(e),
        (rows, tasks) => Ok(collect(
            rows.unwrap_or_default(),
            tasks.unwrap_or_default(),
            now,
        )),
    }
}
