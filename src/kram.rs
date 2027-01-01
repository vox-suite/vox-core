//! Append-only personal actions. No projection, agent access or history endpoint.
mod envelope;
use crate::{StorageHost, backend, stmt};
use chrono::{DateTime, Utc};
pub(crate) use envelope::Sealer;
use rust_decimal::Decimal;
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, Create, Data, Field, FieldType, FunctionOperation, Manifest, ModelAccess,
    ModuleFunction, ModuleKind, ModuleSpec, RegisteredFunction, Resource, Result, Slot,
    StorageAccess, StorageError,
};

pub const MODULE: &str = "kram";
const RESOURCE: &str = "entries";
struct RecordAction;
impl ModuleFunction for RecordAction {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "record_action",
        label: "Record action",
        icon: "stamp",
        purpose: "Save one private activity",
        operation: FunctionOperation::Import,
        resource: Some(RESOURCE),
        input_schema: "kram.record.v1",
        output_schema: "kram.receipt.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
pub(crate) const ACTIONS: &str = "actions";
pub(crate) struct Configure;
impl ModuleFunction for Configure {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "configure_actions",
        label: "Configure actions",
        purpose: "Manage personal widget controls",
        resource: Some(ACTIONS),
        input_schema: "actions.configure.v1",
        output_schema: "actions.list.v1",
        ..RecordAction::FUNCTION
    };
}
pub(crate) struct List;
impl ModuleFunction for List {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "list_actions",
        label: "List actions",
        purpose: "Show controls and their latest update",
        operation: FunctionOperation::Read,
        input_schema: "actions.list.v1",
        ..Configure::FUNCTION
    };
}
static FUNCTIONS: [RegisteredFunction; 3] = [
    RegisteredFunction::new(&RecordAction),
    RegisteredFunction::new(&Configure),
    RegisteredFunction::new(&List),
];

pub fn spec() -> ModuleSpec {
    let fields: std::collections::BTreeMap<_, _> =
        ["operation_id", "key_id", "kem", "wrapped_key", "ciphertext"]
            .into_iter()
            .map(|name| {
                let required = true;
                let kind = if name == "operation_id" {
                    FieldType::Id
                } else {
                    FieldType::Text
                };
                (
                    name.into(),
                    Field {
                        kind,
                        required,
                        nullable: !required,
                        meaning: None,
                        choices: vec![],
                        fields: None,
                        items: None,
                    },
                )
            })
            .collect();
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![
                Resource {
                    name: RESOURCE.into(),
                    version: 1,
                    provider_keys: false,
                    fields: fields.clone(),
                },
                Resource {
                    name: ACTIONS.into(),
                    version: 1,
                    provider_keys: false,
                    fields: [("sealed".into(), fields["ciphertext"].clone())]
                        .into_iter()
                        .collect(),
                },
            ],
        },
        "Actions",
        "Record your own actions privately",
        ModuleKind::Module,
    );
    spec.storage.push(StorageAccess {
        resource: RESOURCE.into(),
        read: false,
        write: true,
        delete: false,
        purpose: "Save private actions",
    });
    spec.storage.push(StorageAccess {
        resource: ACTIONS.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Manage widget controls and last update times",
    });
    spec.functions = &FUNCTIONS;
    spec.slots.push(Slot {
        id: "capture",
        capacity: 1,
    });
    spec
}

pub async fn initialize(host: &StorageHost) -> Result<()> {
    let spec = spec();
    host.provision(&spec.manifest()).await?;
    // Upgrade only an exact legacy binding. Never widen entry access or revive a revocation.
    let grants: Vec<_> = spec
        .storage
        .iter()
        .map(crate::policy::Grant::from_access)
        .collect();
    host.admin
        .execute(stmt(
            "UPDATE vox_storage.bindings SET grants=$3 WHERE module=$1 AND active AND grants=$2",
            [
                MODULE.into(),
                json!(&grants[..1]).into(),
                json!(grants).into(),
            ],
        ))
        .await
        .map_err(backend)?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    operation_id: Uuid,
    occurred_at: DateTime<Utc>,
    time_zone: String,
    source: String,
    kind: String,
    amount: Option<serde_json::Number>,
    unit: Option<String>,
    activity: Option<String>,
    book: Option<String>,
    why: Option<String>,
}

fn invalid() -> StorageError {
    StorageError::Invalid("Invalid action".into())
}
fn text(s: Option<&str>, limit: usize) -> Result<Option<&str>> {
    let value = s.map(str::trim).filter(|s| !s.is_empty());
    if value.is_some_and(|s| s.contains('\0') || s.chars().count() > limit) {
        return Err(invalid());
    }
    Ok(value)
}

impl Entry {
    fn create(&self) -> Result<Create> {
        let zone = self
            .time_zone
            .parse::<chrono_tz::Tz>()
            .map_err(|_| invalid())?;
        let date = self.occurred_at.with_timezone(&zone).date_naive();
        let book = text(self.book.as_deref(), 256)?;
        let why = text(self.why.as_deref(), 512)?;
        let activity = text(self.activity.as_deref(), 180)?;
        let unit = text(self.unit.as_deref(), 32)?;
        let amount = self
            .amount
            .as_ref()
            .map(|n| {
                Decimal::from_str_exact(&n.to_string())
                    .map(|v| v.normalize())
                    .map_err(|_| invalid())
            })
            .transpose()?;
        let whole = amount.is_some_and(|v| v.scale() == 0);
        let valid = match self.kind.as_str() {
            "pushups" => whole && unit == Some("rep"),
            "reading.pages" => whole && unit == Some("page"),
            "reading.day" | "custom.once" => amount.is_none() && unit.is_none(),
            "reading.finished" => book.is_some() && amount.is_none() && unit.is_none(),
            "custom.amount" => amount.is_some() && unit.is_some(),
            "custom.duration" => whole && unit == Some("minute"),
            _ => false,
        };
        if !valid
            || self.operation_id.is_nil()
            || !matches!(
                self.source.as_str(),
                "android" | "android_widget" | "mac" | "mac_widget"
            )
            || (book.is_some() && !self.kind.starts_with("reading."))
            || activity.is_some() != self.kind.starts_with("custom.")
            || amount.is_some_and(|a| {
                a <= Decimal::ZERO || a.scale() > 3 || a > Decimal::from(999_999_999)
            })
        {
            return Err(invalid());
        }
        let data: Data = serde_json::from_value(json!({
            "occurred_at":self.occurred_at,"time_zone":zone.name(),"local_date":date,
            "kind":self.kind,"source":self.source,"unit":unit,"amount":amount.map(|v|v.to_string()),
            "activity":activity,"book":book,"why":why
        }))
        .map_err(|_| invalid())?;
        Ok(Create {
            operation_id: self.operation_id,
            schema_version: 1,
            data,
        })
    }
}

pub(crate) async fn record(
    host: &StorageHost,
    sealer: &Sealer,
    tenant: Uuid,
    input: Entry,
) -> Result<()> {
    append(host, sealer, tenant, input, None).await
}

pub(crate) async fn append(
    host: &StorageHost,
    sealer: &Sealer,
    tenant: Uuid,
    input: Entry,
    detail: Option<serde_json::Value>,
) -> Result<()> {
    crate::modules::spec(MODULE)
        .ok_or(StorageError::NotFound)?
        .function::<RecordAction>()?;
    let mut draft = input.create()?;
    if let Some(detail) = detail {
        draft.data.insert("action".into(), detail);
    }
    let (create, fingerprint) = sealer.encrypt(tenant, draft)?;
    let scope = scope(host, tenant).await?;
    scope
        .create_with_fingerprint(RESOURCE, create, fingerprint)
        .await?;
    Ok(())
}

pub(crate) async fn scope(host: &StorageHost, tenant: Uuid) -> Result<crate::ScopedStorage> {
    // Serialize first use. A revoked binding must never be silently re-granted.
    let tx = host.admin.begin().await.map_err(backend)?;
    tx.query_one(stmt(
        "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
        [format!("kram:{tenant}").into()],
    ))
    .await
    .map_err(backend)?;
    let scope = match host.active_module_scope(&tx, tenant, MODULE).await? {
        Some(s) => s,
        None => {
            if tx
                .query_one(stmt(
                    "SELECT 1 FROM vox_storage.bindings WHERE tenant_id=$1 AND module=$2",
                    [tenant.into(), MODULE.into()],
                ))
                .await
                .map_err(backend)?
                .is_some()
            {
                return Err(StorageError::Denied);
            }
            host.grant_installed_module_in(&tx, tenant, MODULE).await?
        }
    };
    tx.commit().await.map_err(backend)?;
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::kem::{DecapsulationKey, ML_KEM_768};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use vox_connections::Storage;
    fn keys() -> (Sealer, DecapsulationKey) {
        let private = DecapsulationKey::generate(&ML_KEM_768).unwrap();
        let bytes = private.key_bytes().unwrap();
        let restored = DecapsulationKey::new(&ML_KEM_768, bytes.as_ref()).unwrap();
        let public = private.encapsulation_key().unwrap().key_bytes().unwrap();
        (
            Sealer::new(&STANDARD.encode(public.as_ref()), &[7; 32]).unwrap(),
            restored,
        )
    }
    #[test]
    fn envelope_roundtrip() {
        let (key, private) = keys();
        let tenant = Uuid::new_v4();
        let plain = parse(entry());
        let (a, fa) = key.encrypt(tenant, plain.create().unwrap()).unwrap();
        let (b, fb) = key.encrypt(tenant, plain.create().unwrap()).unwrap();
        assert_eq!(fa, fb);
        assert_ne!(a.data, b.data);
        assert_eq!(
            envelope::recover(tenant, &private, &a.data).unwrap(),
            plain.create().unwrap().data
        );
        assert!(envelope::recover(Uuid::new_v4(), &private, &a.data).is_err());
        let mut changed = a.data;
        changed.insert("ciphertext".into(), b.data["ciphertext"].clone());
        assert!(envelope::recover(tenant, &private, &changed).is_err());
    }
    fn entry() -> serde_json::Value {
        json!({"operation_id":Uuid::new_v4(),"occurred_at":"2027-01-01T23:56:00Z","time_zone":"Asia/Kolkata","source":"mac_widget","kind":"reading.pages","book":" Dune ","why":"Quiet time","amount":12,"unit":"page"})
    }
    fn parse(v: serde_json::Value) -> Entry {
        serde_json::from_value(v).unwrap()
    }
    #[test]
    fn contract_and_variants() {
        let spec = spec();
        spec.validate().unwrap();
        assert!(!spec.storage[0].read && spec.storage[0].write && spec.exports.is_empty());
        assert_eq!(spec.functions[0].descriptor.model_access, ModelAccess::None);
        let data = parse(entry()).create().unwrap().data;
        assert_eq!(data["local_date"], "2027-01-02");
        assert_eq!(data["book"], "Dune");
        for (kind, amount, unit, activity, book) in [
            ("reading.day", None, None, None, None),
            ("reading.finished", None, None, None, Some("Dune")),
            ("pushups", Some(10.0), Some("rep"), None, None),
            ("custom.once", None, None, Some("Called Dad"), None),
            ("custom.amount", Some(3.125), Some("km"), Some("Walk"), None),
            (
                "custom.duration",
                Some(15.0),
                Some("minute"),
                Some("Guitar"),
                None,
            ),
        ] {
            let mut v = entry();
            for (key, value) in
                json!({"kind":kind,"amount":amount,"unit":unit,"activity":activity,"book":book})
                    .as_object()
                    .unwrap()
            {
                v[key] = value.clone()
            }
            assert!(parse(v).create().is_ok(), "{kind}");
        }
        for (key, value) in [
            ("amount", json!(0)),
            ("amount", json!(1.2)),
            ("unit", json!("rep")),
            ("kind", json!("reading.finished")),
            ("activity", json!("run")),
            ("time_zone", json!("unrecognized")),
        ] {
            let mut v = entry();
            v[key] = value;
            assert!(parse(v).create().is_err());
        }
    }

    #[tokio::test]
    #[ignore = "isolated Postgres"]
    async fn write_only_idempotent() {
        let host = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        initialize(&host).await.unwrap();
        let (key, private) = keys();
        let owner = Uuid::new_v4();
        let v = entry();
        let (a, b) = tokio::join!(
            record(&host, &key, owner, parse(v.clone())),
            record(&host, &key, owner, parse(v.clone()))
        );
        a.unwrap();
        b.unwrap();
        let scope = host
            .active_module_scope(&host.admin, owner, MODULE)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            scope.list(RESOURCE, None, 10).await,
            Err(StorageError::Denied)
        ));
        let mut conflict = v.clone();
        conflict["book"] = json!("other");
        assert!(record(&host, &key, owner, parse(conflict)).await.is_err());
        record(&host, &key, Uuid::new_v4(), parse(v.clone()))
            .await
            .unwrap();
        let table = crate::provisioning::registered(&host.admin, MODULE, RESOURCE)
            .await
            .unwrap()
            .unwrap()
            .table();
        let rows = host
            .admin
            .query_all(stmt(
                format!(
                    "SELECT to_jsonb(t) AS stored FROM vox_storage.{table} t WHERE tenant_id=$1"
                ),
                [owner.into()],
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let stored = crate::column::<serde_json::Value>(&rows[0], "stored").unwrap();
        assert!(!stored.to_string().contains("Dune"));
        let encrypted = spec().resources[0]
            .fields
            .keys()
            .map(|k| (k.clone(), stored[format!("f_{k}")].clone()))
            .collect();
        assert_eq!(
            envelope::recover(owner, &private, &encrypted).unwrap(),
            parse(v.clone()).create().unwrap().data
        );
        host.admin
            .execute(stmt(
                "UPDATE vox_storage.bindings SET active=false WHERE instance_id=$1",
                [scope.instance.into()],
            ))
            .await
            .unwrap();
        assert!(matches!(
            record(&host, &key, owner, parse(v)).await,
            Err(StorageError::Denied)
        ));
    }
}
