//! Owner-managed personal memory. Only bounded, read-only projections enter general text chat.
pub(crate) mod chat;
pub(super) mod pilot;
use super::ConnectionService;
use crate::policy::{Operation, TopologyEdge};
use crate::{ScopedStorage, StorageHost, backend, records::memory::Store, stmt};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
pub use pilot::Feedback;
use ring::hmac;
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, Field, FieldType, FunctionOperation, Manifest, ModelAccess, ModuleFunction,
    ModuleKind, ModuleSpec, RegisteredFunction, Resource, Result, StorageAccess, StorageError,
};

pub const MODULE: &str = "memory";
pub(crate) const ITEMS: &str = "items";
pub(crate) const CONTROLS: &str = "controls";
pub(crate) const LIMIT: usize = 500;

trait Handler: ModuleFunction {
    fn mode(&self) -> Mode;
}
macro_rules! functions {
    ($($ty:ident, $mode:ident, $id:literal, $label:literal, $purpose:literal, $op:ident, $resource:ident, $output:literal;)+) => {
        $(
            struct $ty;
            impl Handler for $ty {
                fn mode(&self)->Mode { Mode::$mode }
            }
            impl ModuleFunction for $ty {
                const MODULE:&'static str=MODULE;
                const FUNCTION:ConnectorFunction=ConnectorFunction{
                    id:$id, label:$label, icon:"notebook", purpose:$purpose,
                    operation:FunctionOperation::$op, resource:Some($resource),
                    input_schema:concat!("memory.",$id,".v1"), output_schema:$output,
                    event_export:None,export_id:None,model_access:ModelAccess::None,
                };
            }
        )+
        fn mode_for(id:&str)->Option<Mode> {
            match id { $($id=>Some($ty.mode()),)+ _=>None }
        }
        static FUNCTIONS:&[RegisteredFunction]=&[$(RegisteredFunction::new(&$ty)),+];
    };
}
functions! {
    Rate, Rate, "rate_memory","Rate recall","Count voluntary feedback on this recall without saving the question or note",Import,CONTROLS,"memory.feedback.v1";
    Context, List, "memory_context","Personalize text answers","Share automatic preferences and matching notes for general questions",Project,ITEMS,"memory.context.v1";
    Recall, List, "recall_memory","Recall saved memories","Find a saved note or preference by subject, alias or preference key",Project,ITEMS,"memory.context.v1";
    Propose, List, "propose_memory","Suggest a change","Preview a requested save, correction or removal for owner review",Project,ITEMS,"memory.proposal.v1";
    Access, Access, "get_memory_access","Memory settings","Check saved preferences for access",Read,CONTROLS,"memory.policy.v1";
    Configure, Configure, "set_memory_access","Change memory settings","Store the owner's choice about future use",Import,CONTROLS,"memory.receipt.v1";
    List, List, "list_memories","Saved memories","List the owner's saved memories",Read,ITEMS,"memory.page.v1";
    Get, Get, "get_memory","View memory","Open one saved memory",Read,ITEMS,"memory.item.v1";
    Add, Save, "save_memory","Save memory","Save a preference or personal note",Import,ITEMS,"memory.receipt.v1";
    Edit, Save, "update_memory","Edit memory","Replace an existing memory at its current revision",Import,ITEMS,"memory.receipt.v1";
    Forget, Forget, "forget_memory","Forget memory","Erase one selected memory",Import,ITEMS,"memory.receipt.v1";
    Reset, Reset, "forget_all_memories","Forget all memories","Erase all saved memories after confirmation",Import,ITEMS,"memory.receipt.v1";
}

pub fn spec() -> ModuleSpec {
    let resource = |name: &str, fields: Vec<(&str, FieldType)>| Resource {
        name: name.into(),
        version: 1,
        provider_keys: false,
        fields: fields
            .into_iter()
            .map(|(name, kind)| {
                (
                    name.into(),
                    Field {
                        kind,
                        required: true,
                        nullable: false,
                        meaning: None,
                        choices: vec![],
                        fields: None,
                        items: None,
                    },
                )
            })
            .collect(),
    };
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![
                resource(
                    CONTROLS,
                    vec![
                        ("enabled", FieldType::Boolean),
                        ("change_id", FieldType::Id),
                    ],
                ),
                resource(ITEMS, vec![("sealed", FieldType::Text)]),
            ],
        },
        "Personal memory",
        "Agent access off. Your notes and preferences sync across devices.",
        ModuleKind::Module,
    );
    spec.storage = vec![
        StorageAccess {
            resource: CONTROLS.into(),
            read: true,
            write: true,
            delete: false,
            purpose: "Manage memory settings and revisions",
        },
        StorageAccess {
            resource: ITEMS.into(),
            read: true,
            write: true,
            delete: true,
            purpose: "Save, review and erase personal memories",
        },
    ];
    spec.slots.push(vox_connections::Slot {
        id: "memory_manager",
        capacity: 1,
    });
    spec.functions = FUNCTIONS;
    spec
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Preference {
    AnswerLength,
    Language,
    IncludeExample,
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Content {
    Preference {
        key: Preference,
        value: String,
        #[serde(default)]
        apply_automatically: bool,
    },
    Note {
        subject: String,
        value: String,
        #[serde(default)]
        aliases: Vec<String>,
    },
}

fn invalid() -> StorageError {
    StorageError::Invalid("Invalid memory request".into())
}
fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
fn valid(s: &str, max: usize) -> bool {
    !s.is_empty() && s == s.trim() && s.chars().count() <= max && !s.chars().any(char::is_control)
}
fn sensitive(s: &str) -> bool {
    let s = normalized(s);
    [
        "password",
        "passcode",
        "private key",
        "api key",
        "api_key",
        "secret key",
        "one-time code",
        "one time code",
        "otp",
        "bearer ",
        "sk-",
        "ghp_",
    ]
    .iter()
    .any(|key| s.starts_with(key) || s.contains(&format!(" {key}")))
}
impl Content {
    fn valid(&self) -> bool {
        match self {
            Self::Preference { key, value, .. } => match key {
                Preference::AnswerLength => {
                    matches!(value.as_str(), "concise" | "balanced" | "detailed")
                }
                Preference::IncludeExample => matches!(value.as_str(), "yes" | "no"),
                Preference::Language => {
                    valid(value, 48)
                        && value
                            .chars()
                            .all(|c| c.is_alphabetic() || matches!(c, ' ' | '-'))
                        && !sensitive(value)
                }
            },
            Self::Note {
                subject,
                value,
                aliases,
            } => {
                valid(subject, 96)
                    && valid(value, 320)
                    && !sensitive(subject)
                    && !sensitive(value)
                    && aliases.len() <= 5
                    && aliases.iter().enumerate().all(|(i, a)| {
                        valid(a, 80)
                            && !sensitive(a)
                            && normalized(a) != normalized(subject)
                            && !aliases[..i].iter().any(|b| normalized(a) == normalized(b))
                    })
            }
        }
    }
    fn same_kind(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Note { .. }, Self::Note { .. }) => true,
            (Self::Preference { key, .. }, Self::Preference { key: other, .. }) => key == other,
            _ => false,
        }
    }
    fn duplicate(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Preference { key, .. }, Self::Preference { key: k, .. }) => key == k,
            (
                Self::Note { subject, value, .. },
                Self::Note {
                    subject: s,
                    value: v,
                    ..
                },
            ) => normalized(subject) == normalized(s) && normalized(value) == normalized(v),
            _ => false,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    content: Content,
    expires_at: Option<DateTime<Utc>>,
}
// Describes where the owner reviewed this revision. Never an authorization signal.
#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
enum Origin {
    #[default]
    Manual,
    Chat,
    Voice,
}
#[derive(Deserialize, Serialize)]
struct Saved {
    #[serde(default)]
    origin: Origin,
    #[serde(flatten)]
    draft: Draft,
    confirmed_at: DateTime<Utc>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Write<T> {
    operation_id: Uuid,
    expected_generation: i64,
    change: T,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    enabled: bool,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    item: Draft,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    expected_revision: i64,
    item: Draft,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delete {
    expected_revision: i64,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Clear {
    confirm: bool,
    expected_count: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub after: Option<Uuid>,
    pub limit: Option<usize>,
    pub generation: Option<i64>,
}

#[derive(Serialize, Default)]
pub struct Policy {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub chat_available: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub supports_origin: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub voice_available: bool,
    pub enabled: bool,
    pub generation: i64,
    pub agent_access: bool,
}
#[derive(Serialize)]
pub struct Item {
    id: Uuid,
    revision: i64,
    #[serde(flatten)]
    saved: Saved,
}
#[derive(Serialize)]
pub struct Listing {
    pub generation: i64,
    total: usize,
    items: Vec<Item>,
    next_cursor: Option<Uuid>,
}
#[derive(Serialize)]
pub struct Outcome {
    operation_id: Uuid,
    generation: i64,
    replayed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<i64>,
}

pub(super) fn receipt_key(key: &[u8; 32]) -> hmac::Key {
    let root = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::Key::new(
        hmac::HMAC_SHA256,
        hmac::sign(&root, b"vox.memory.receipts.v1").as_ref(),
    )
}

pub struct Memory<'a> {
    service: &'a ConnectionService,
    owner: Uuid,
}
impl ConnectionService {
    pub async fn enable_memory(mut self) -> Result<Self> {
        self.storage.provision(&spec().manifest()).await?;
        self.memory_enabled = true;
        Ok(self)
    }
    pub async fn memory_available(&self, owner: Uuid, installed: bool) -> Result<bool> {
        if installed || !self.memory_enabled {
            return Ok(installed);
        }
        // A revoked binding must never look like a fresh installation.
        match binding(&self.storage, owner, false).await {
            Err(StorageError::Denied) => Ok(false),
            Err(error) => Err(error),
            Ok(scope) => Ok(scope.is_none()),
        }
    }
    pub fn with_memory_chat(mut self) -> Self {
        self.memory_chat = self.memory_enabled;
        self
    }
    pub fn with_memory_voice(mut self) -> Self {
        self.memory_voice = self.memory_chat;
        self
    }
    pub fn memory_voice_enabled(&self, owner: Uuid) -> bool {
        self.memory_voice && self.memory_chat_enabled(owner)
    }
    fn memory_chat_enabled(&self, owner: Uuid) -> bool {
        self.memory_enabled
            && self.memory_chat
            && self.memory_pilot.as_ref().is_none_or(|p| p.contains(owner))
    }
    pub fn memory_enabled(&self) -> bool {
        self.memory_enabled
    }
    pub fn memory(&self, owner: Uuid) -> Result<Memory<'_>> {
        if owner.is_nil() {
            return Err(StorageError::Denied);
        }
        Ok(Memory {
            service: self,
            owner,
        })
    }
}

async fn binding(host: &StorageHost, owner: Uuid, install: bool) -> Result<Option<ScopedStorage>> {
    let tx = host.admin.begin().await.map_err(backend)?;
    if install {
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            [format!("memory:{owner}").into()],
        ))
        .await
        .map_err(backend)?;
    }
    let rows = tx
        .query_all(stmt(
            "SELECT active FROM vox_storage.bindings WHERE tenant_id=$1 AND module=$2",
            [owner.into(), MODULE.into()],
        ))
        .await
        .map_err(backend)?;
    let scope = match rows.as_slice() {
        [] if install => Some(host.grant_installed_module_in(&tx, owner, MODULE).await?),
        [] => None,
        [row] if crate::column::<bool>(row, "active")? => Some(
            host.active_module_scope(&tx, owner, MODULE)
                .await?
                .ok_or(StorageError::Denied)?,
        ),
        _ => return Err(StorageError::Denied),
    };
    tx.commit().await.map_err(backend)?;
    Ok(scope)
}

fn handler<F: Handler>() -> Result<&'static F> {
    crate::modules::spec(MODULE)
        .ok_or(StorageError::Denied)?
        .function::<F>()
}

impl Memory<'_> {
    fn context(&self, id: Uuid) -> String {
        format!("vox.memory.v1:{}:{id}", self.owner)
    }
    fn decode(&self, record: &vox_connections::Record) -> Result<Item> {
        let id = record.receipt.source.record_id;
        let sealed = record.data["sealed"]
            .as_str()
            .ok_or(StorageError::Backend)?;
        let saved = self
            .service
            .cipher
            .open(
                &self.context(id),
                STANDARD.decode(sealed).map_err(|_| StorageError::Backend)?,
            )
            .map_err(|_| StorageError::Backend)?;
        Ok(Item {
            id,
            revision: record.receipt.revision,
            saved,
        })
    }

    pub async fn access(&self) -> Result<Policy> {
        handler::<Access>()?;
        let chat_available = self.service.memory_chat_enabled(self.owner);
        let Some(scope) = binding(&self.service.storage, self.owner, false).await? else {
            if !self.service.memory_enabled {
                return Err(StorageError::NotFound);
            }
            return Ok(Policy {
                chat_available,
                supports_origin: self.service.memory_enabled,
                voice_available: self.service.memory_voice_enabled(self.owner),
                ..Default::default()
            });
        };
        let store = Store::open(&scope, Mode::Access).await?;
        let mut policy = store.policy()?;
        store.close().await?;
        policy.chat_available = chat_available;
        policy.supports_origin = self.service.memory_enabled;
        policy.voice_available = self.service.memory_voice_enabled(self.owner);
        if policy.enabled && chat_available {
            policy.agent_access = self
                .chat_grant()
                .await?
                .is_some_and(|g| g.generation == policy.generation);
        }
        Ok(policy)
    }

    pub async fn list(&self, page: Page) -> Result<Listing> {
        handler::<List>()?;
        let limit = page.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) || (page.after.is_some() && page.generation.is_none()) {
            return Err(invalid());
        }
        let Some(scope) = binding(&self.service.storage, self.owner, false).await? else {
            if !self.service.memory_enabled {
                return Err(StorageError::NotFound);
            }
            if page.generation.is_some_and(|g| g != 0) {
                return Err(StorageError::Conflict);
            }
            return Ok(Listing {
                generation: 0,
                total: 0,
                items: vec![],
                next_cursor: None,
            });
        };
        let store = Store::open(&scope, Mode::List).await?;
        let generation = store.policy()?.generation;
        if page.generation.is_some_and(|g| g != generation) {
            return Err(StorageError::Conflict);
        }
        let records = store.items().await?;
        let total = records.len();
        let mut items = records
            .iter()
            .filter(|r| page.after.is_none_or(|a| r.receipt.source.record_id > a))
            .take(limit + 1)
            .map(|r| self.decode(r))
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = if items.len() > limit {
            items.pop();
            items.last().map(|i| i.id)
        } else {
            None
        };
        store.close().await?;
        Ok(Listing {
            generation,
            total,
            items,
            next_cursor,
        })
    }

    pub async fn get(&self, id: Uuid) -> Result<Item> {
        handler::<Get>()?;
        let scope = binding(&self.service.storage, self.owner, false)
            .await?
            .ok_or(StorageError::NotFound)?;
        let (record, tx) = scope.read_bound(ITEMS, id).await?;
        tx.commit().await.map_err(backend)?;
        self.decode(&record.ok_or(StorageError::NotFound)?)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Access,
    Get,
    List,
    Configure,
    Rate,
    Save,
    Forget,
    Reset,
}
impl Mode {
    pub(crate) fn permissions(self) -> Vec<(Option<&'static str>, Operation)> {
        if self == Self::Get {
            return vec![(Some(ITEMS), Operation::Read)];
        }
        let mut required = vec![(Some(CONTROLS), Operation::Read)];
        if !matches!(self, Self::Access | Self::List) {
            required.push((Some(CONTROLS), Operation::Write))
        }
        if !matches!(self, Self::Access | Self::Configure) {
            required.push((Some(ITEMS), Operation::Read))
        }
        match self {
            Self::Forget | Self::Reset => required.push((Some(ITEMS), Operation::Delete)),
            Self::Save => required.push((Some(ITEMS), Operation::Write)),
            _ => (),
        }
        required
    }
    fn active(self, enabled: bool) -> bool {
        enabled || !matches!(self, Self::Configure | Self::Save)
    }
}

// Show only operations backed by the same grants as the runtime. A fresh
// account can explicitly install the module on its first owner write.
pub fn project_catalog(module: &mut serde_json::Value, edges: &[TopologyEdge], enabled: bool) {
    let instance = edges.iter().find_map(|e| e.storage_instance(MODULE));
    module["instance_id"] = serde_json::json!(instance);
    if !enabled {
        module["description"] = "Agent access off. You can review or forget saved memories.".into()
    }
    let allows = |resource: &str, op| edges.iter().any(|e| e.storage_allows(MODULE, resource, op));
    if let Some(functions) = module["capabilities"].as_array_mut() {
        functions.retain(|f| {
            if f["operation"] == "project" || f["id"] == Rate::FUNCTION.id {
                return false;
            }
            let Some(mode) = f["id"].as_str().and_then(mode_for) else {
                return false;
            };
            if instance.is_none() {
                return enabled
                    && f["id"] != Edit::FUNCTION.id
                    && matches!(
                        mode,
                        Mode::Access | Mode::List | Mode::Configure | Mode::Save
                    );
            }
            mode.active(enabled)
                && mode
                    .permissions()
                    .iter()
                    .all(|(r, op)| r.is_some_and(|resource| allows(resource, *op)))
        });
    }
    module["functions"] = module["capabilities"].clone();
    if let Some(resources) = module["storage"].as_array_mut() {
        for grant in resources {
            for (key, op) in [
                ("read", Operation::Read),
                ("write", Operation::Write),
                ("delete", Operation::Delete),
            ] {
                grant[key] = allows(grant["resource"].as_str().unwrap_or_default(), op).into();
            }
        }
    }
}
#[derive(Serialize)]
pub enum Mutation {
    Settings(Write<Settings>),
    Add(Write<Create>),
    Edit(Uuid, Write<Update>),
    Forget(Uuid, Write<Delete>),
    Reset(Write<Clear>),
}
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("memory already exists")]
    Duplicate,
    #[error("memory limit reached")]
    Full,
    #[error(transparent)]
    Storage(#[from] StorageError),
}

impl Memory<'_> {
    pub async fn apply(&self, mutation: Mutation) -> std::result::Result<Outcome, WriteError> {
        use Mutation::*;
        // Only owner reads and erasure remain available after rollout is disabled.
        let (mode, operation_id, expected) = match &mutation {
            Settings(w) => (
                handler::<self::Configure>()?.mode(),
                w.operation_id,
                w.expected_generation,
            ),
            Add(w) => (
                handler::<self::Add>()?.mode(),
                w.operation_id,
                w.expected_generation,
            ),
            Edit(_, w) => (
                handler::<self::Edit>()?.mode(),
                w.operation_id,
                w.expected_generation,
            ),
            Forget(_, w) => (
                handler::<self::Forget>()?.mode(),
                w.operation_id,
                w.expected_generation,
            ),
            Reset(w) => (
                handler::<self::Reset>()?.mode(),
                w.operation_id,
                w.expected_generation,
            ),
        };
        if !mode.active(self.service.memory_enabled) {
            return Err(StorageError::Denied.into());
        }
        let (target, revision, draft) = match &mutation {
            Add(w) => (None, None, Some(&w.change.item)),
            Edit(id, w) => (
                Some(*id),
                Some(w.change.expected_revision),
                Some(&w.change.item),
            ),
            Forget(id, w) => (Some(*id), Some(w.change.expected_revision), None),
            Reset(w) if !w.change.confirm => return Err(invalid().into()),
            _ => (None, None, None),
        };
        if operation_id.is_nil()
            || expected < 0
            || revision.is_some_and(|r| r < 1)
            || target.is_some_and(|id| id.is_nil())
            || draft.is_some_and(|d| !d.content.valid())
        {
            return Err(invalid().into());
        }
        let generation = expected.checked_add(1).ok_or_else(invalid)?;
        let bytes =
            serde_json::to_vec(&(self.owner, &mutation)).map_err(|_| StorageError::Backend)?;
        let fingerprint = hmac::sign(&self.service.memory_key, &bytes)
            .as_ref()
            .to_vec();
        // An expired first request must never install a binding. A replay may
        // still return its original receipt after the saved item expires.
        let expired = draft.is_some_and(|d| d.expires_at.is_some_and(|e| e <= Utc::now()));
        let install = !expired && expected == 0 && matches!(mutation, Settings(_) | Add(_));
        let scope = binding(&self.service.storage, self.owner, install)
            .await?
            .ok_or_else(|| {
                if expired {
                    invalid()
                } else {
                    StorageError::NotFound
                }
            })?;
        let mut store = Store::open(&scope, mode).await?;
        let outcome = |receipt: vox_connections::Receipt, replayed: bool| {
            let item = matches!(mode, Mode::Save | Mode::Forget);
            Outcome {
                operation_id,
                generation,
                replayed,
                id: item.then_some(receipt.source.record_id),
                revision: item.then_some(receipt.revision),
            }
        };
        if let Some(receipt) = store.previous(operation_id, &fingerprint).await? {
            store.close().await?;
            return Ok(outcome(receipt, true));
        }
        let policy = store.policy()?;
        if expected != policy.generation {
            return Err(StorageError::Conflict.into());
        }
        let mut enabled = policy.enabled;
        let receipt = match mutation {
            Settings(w) => {
                enabled = w.change.enabled;
                None
            }
            Reset(w) => {
                store.reset(w.change.expected_count).await?;
                None
            }
            Forget(id, w) => Some(store.forget(id, w.change.expected_revision).await?),
            Add(Write {
                change:
                    Create {
                        item: draft,
                        origin,
                    },
                ..
            })
            | Edit(
                _,
                Write {
                    change:
                        Update {
                            item: draft,
                            origin,
                            ..
                        },
                    ..
                },
            ) => {
                let now = Utc::now();
                if draft.expires_at.is_some_and(|e| e <= now) {
                    return Err(invalid().into());
                }
                let records = store.items().await?;
                if target.is_none() && records.len() >= LIMIT {
                    return Err(WriteError::Full);
                }
                for record in records {
                    let previous = self.decode(&record)?.saved.draft.content;
                    if Some(record.receipt.source.record_id) == target {
                        if !draft.content.same_kind(&previous) {
                            return Err(invalid().into());
                        }
                    } else if draft.content.duplicate(&previous) {
                        return Err(WriteError::Duplicate);
                    }
                }
                let id = target.unwrap_or_else(Uuid::new_v4);
                let saved = Saved {
                    origin: origin.unwrap_or_default(),
                    draft,
                    confirmed_at: now,
                };
                let sealed = self
                    .service
                    .cipher
                    .seal(&self.context(id), &saved)
                    .map_err(|_| StorageError::Backend)?;
                Some(store.save(id, revision, STANDARD.encode(sealed)).await?)
            }
        };
        let receipt = store
            .commit(enabled, operation_id, fingerprint, receipt)
            .await?;
        if enabled && mode == Mode::Save && target.is_some() {
            self.count("edit");
        }
        Ok(outcome(receipt, false))
    }
}

#[cfg(test)]
mod tests;
