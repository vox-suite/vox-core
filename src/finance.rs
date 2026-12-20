//! Finance is the only publisher of money activity. Connector credentials and
//! source-specific payloads never enter the Timeline projection.
use crate::{ScopedStorage, StorageHost, backend, stmt};
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde_json::json;
use uuid::Uuid;
use vox_connections::{
    ACTIVITY_SCHEMA, ActivityChange, ConnectorFunction, Export, Field, FieldType,
    FunctionOperation, Manifest, ModelAccess, ModuleFunction, ModuleKind, ModuleSpec,
    ProjectedRecord, Record, RegisteredFunction, Resource, Result, SourceOrder, Storage,
    StorageAccess, StorageError, Upsert,
};

pub const MODULE: &str = "finance";
pub(crate) const RESOURCE: &str = "transactions";

pub struct Emit;
impl ModuleFunction for Emit {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "emit_transaction",
        label: "Publish transaction",
        icon: "banknote",
        purpose: "Show transaction direction and time on Timeline",
        operation: FunctionOperation::Emit,
        resource: Some(RESOURCE),
        input_schema: "vox.record_committed.v1",
        output_schema: "vox.record_change.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
pub struct Reconcile;
impl ModuleFunction for Reconcile {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "reconcile_transactions",
        label: "Reconcile transactions",
        icon: "banknote",
        purpose: "Save posted transactions once per source identity",
        operation: FunctionOperation::Import,
        resource: Some(RESOURCE),
        input_schema: "finance.postings.v1",
        output_schema: "finance.count.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
pub struct TransactionDetails;
impl ModuleFunction for TransactionDetails {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "transaction_details",
        label: "Transaction details",
        icon: "banknote",
        purpose: "Show amount and counterparty for a selected Timeline event",
        operation: FunctionOperation::Read,
        resource: Some(RESOURCE),
        input_schema: "finance.timeline_event_id.v1",
        output_schema: "finance.transaction_details.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
pub struct TransactionAmounts;
impl ModuleFunction for TransactionAmounts {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "transaction_amounts",
        label: "Transaction amounts",
        icon: "banknote",
        purpose: "Show amounts for visible Timeline events",
        operation: FunctionOperation::Read,
        resource: Some(RESOURCE),
        input_schema: "finance.timeline_event_ids.v1",
        output_schema: "finance.transaction_amounts.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
pub struct Spending;
impl ModuleFunction for Spending {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "daily_spending",
        label: "Daily spending",
        icon: "panels-top-left",
        purpose: "Total visible posted debits for Home",
        operation: FunctionOperation::Read,
        resource: Some(RESOURCE),
        input_schema: "home.day.v1",
        output_schema: "finance.debit_total.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
static FUNCTIONS: [RegisteredFunction; 5] = [
    RegisteredFunction::new(&TransactionDetails),
    RegisteredFunction::new(&Emit),
    RegisteredFunction::new(&Reconcile),
    RegisteredFunction::new(&Spending),
    RegisteredFunction::new(&TransactionAmounts),
];
pub fn spec() -> ModuleSpec {
    let fields = [
        ("occurred_at", FieldType::Instant),
        ("direction", FieldType::Text),
        ("amount_minor", FieldType::Text),
        ("currency", FieldType::Text),
        ("merchant", FieldType::Text),
        ("source", FieldType::Text),
    ];
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![Resource {
                name: RESOURCE.into(),
                version: 1,
                provider_keys: true,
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
            }],
        },
        "Finance",
        "Reconcile bank and card transactions and share activity with Timeline",
        ModuleKind::Module,
    );
    spec.storage.push(StorageAccess {
        resource: RESOURCE.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Store reconciled transactions for this account",
    });
    spec.exports.push(Export {
        id: "activity",
        resource: RESOURCE.into(),
        schema: ACTIVITY_SCHEMA,
        fields: vec!["occurred_at", "direction"],
        purpose: "Show direction and time only",
        activity: None,
    });
    spec.functions = &FUNCTIONS;
    spec
}

pub(crate) fn project(record: Record) -> Result<ActivityChange> {
    let title = match record.data.get("direction").and_then(|v| v.as_str()) {
        Some("debit") => "Money out",
        Some("credit") => "Money in",
        _ => return Err(StorageError::Backend),
    };
    let time = record
        .data
        .get("occurred_at")
        .ok_or(StorageError::Backend)?;
    Ok(ActivityChange::Upsert(ProjectedRecord {
        receipt: record.receipt,
        data: [
            ("title".into(), json!(title)),
            ("occurred_at".into(), time.clone()),
        ]
        .into_iter()
        .collect(),
    }))
}

pub struct Finance<'a>(pub(crate) &'a StorageHost);
impl Finance<'_> {
    pub async fn initialize(host: &StorageHost) -> Result<()> {
        host.provision(&spec().manifest()).await
    }
    async fn scope(&self, tenant: Uuid) -> Result<ScopedStorage> {
        let tx = self.0.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            [format!("finance:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        let scope = match self.0.active_module_scope(&tx, tenant, MODULE).await? {
            Some(scope) => scope,
            None => {
                self.0
                    .grant_installed_module_in(&tx, tenant, MODULE)
                    .await?
            }
        };
        tx.commit().await.map_err(backend)?;
        Ok(scope)
    }
    pub async fn instance(&self, tenant: Uuid) -> Result<Uuid> {
        Ok(self.scope(tenant).await?.instance_id())
    }
    pub(crate) async fn daily_spending(
        &self,
        tenant: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        zone: &str,
    ) -> Result<Option<i64>> {
        crate::modules::spec(MODULE)
            .ok_or(StorageError::Denied)?
            .function::<Spending>()?;
        let Some(scope) = self
            .0
            .active_module_scope(&self.0.admin, tenant, MODULE)
            .await?
        else {
            return Ok(None);
        };
        let links = crate::module_links::ModuleLinks(self.0)
            .finance_inputs(tenant, scope.instance_id())
            .await?;
        if links.is_empty() {
            return Ok(None);
        }
        let ids = crate::timeline::Timeline::new(self.0)
            .daily_finance_ids(tenant, &links, now, zone)
            .await?;
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        let row = tx
            .query_one(stmt(
                format!(
                    "SELECT coalesce(sum(f_amount_minor::bigint),0)::bigint AS total FROM {table}
          WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL AND f_currency='INR'
          AND f_direction='debit' AND id IN (SELECT jsonb_array_elements_text($3::jsonb)::uuid)
          AND f_occurred_at BETWEEN date_trunc('day',$4::timestamptz,$5) AND $4"
                ),
                [
                    tenant.into(),
                    scope.instance_id().into(),
                    ids.into(),
                    now.into(),
                    zone.into(),
                ],
            ))
            .await
            .map_err(backend)?
            .ok_or(StorageError::Backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(Some(crate::column(&row, "total")?))
    }

    // Resolve one visible event on demand. Keep financial details out of activity exports.
    pub async fn transaction_details(
        &self,
        tenant: Uuid,
        event: Uuid,
    ) -> Result<serde_json::Value> {
        crate::modules::spec(MODULE)
            .ok_or(StorageError::Denied)?
            .function::<TransactionDetails>()?;
        self.visible_transactions(tenant, &[event], true)
            .await?
            .remove(&event)
            .ok_or(StorageError::NotFound)
    }

    pub async fn transaction_amounts(
        &self,
        tenant: Uuid,
        events: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, serde_json::Value>> {
        crate::modules::spec(MODULE)
            .ok_or(StorageError::Denied)?
            .function::<TransactionAmounts>()?;
        if !(1..=50).contains(&events.len()) {
            return Err(StorageError::Invalid("Expected 1 to 50 event IDs".into()));
        }
        self.visible_transactions(tenant, events, false).await
    }

    async fn visible_transactions(
        &self,
        tenant: Uuid,
        events: &[Uuid],
        details: bool,
    ) -> Result<std::collections::HashMap<Uuid, serde_json::Value>> {
        use std::collections::HashMap;
        // A read must never provision Finance or serialize on its installation lock.
        let Some(scope) = self
            .0
            .active_module_scope(&self.0.admin, tenant, MODULE)
            .await?
        else {
            return Ok(HashMap::new());
        };
        let instance = scope.instance_id();
        let refs = crate::timeline::Timeline::new(self.0)
            .finance_references(tenant, events, instance)
            .await?;
        if refs.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<_> = refs.iter().map(|(_, id, _)| *id).collect();
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        let extra = if details {
            ", 'merchant', f_merchant, 'source', f_source"
        } else {
            ""
        };
        let rows = tx
            .query_all(stmt(
                format!(
            "SELECT id,jsonb_build_object('amount_minor',f_amount_minor,'currency',f_currency,
            'direction',f_direction{extra}) AS payload FROM {table}
            WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
            AND id IN (SELECT jsonb_array_elements_text($3::jsonb)::uuid)"
        ),
                [tenant.into(), instance.into(), json!(ids).into()],
            ))
            .await
            .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        let mut values = HashMap::<Uuid, serde_json::Value>::new();
        for row in rows {
            values.insert(crate::column(&row, "id")?, crate::column(&row, "payload")?);
        }
        let links = crate::module_links::ModuleLinks(self.0)
            .finance_inputs(tenant, instance)
            .await?;
        Ok(refs
            .into_iter()
            .filter(|(_, _, link)| links.contains(link))
            .filter_map(|(event, id, _)| Some((event, values.get(&id)?.clone())))
            .collect())
    }

    pub(crate) async fn ingest(&self, tenant: Uuid, rows: Vec<Posting>) -> Result<usize> {
        crate::modules::spec(MODULE)
            .ok_or(StorageError::Denied)?
            .function::<Reconcile>()?;
        let scope = self.scope(tenant).await?;
        let fence = scope.begin_sync().await?;
        let mut changed = 0;
        for row in rows {
            match scope.upsert(RESOURCE, row.upsert(fence)).await {
                Ok(saved) => changed += usize::from(saved.changed),
                Err(StorageError::Deleted) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(changed)
    }
}

pub(crate) struct Posting {
    pub id: String,
    pub occurred_at: chrono::DateTime<chrono::Utc>,
    pub amount_minor: i64,
    pub direction: &'static str,
    pub merchant: String,
}
impl Posting {
    fn upsert(self, fence: i64) -> Upsert {
        Upsert {
            schema_version: 1,
            provider_key: format!("fold:{}", self.id),
            order: SourceOrder::Fence(fence),
            data: [
                ("occurred_at".into(), json!(self.occurred_at)),
                ("direction".into(), json!(self.direction)),
                ("amount_minor".into(), json!(self.amount_minor.to_string())),
                ("currency".into(), json!("INR")),
                ("merchant".into(), json!(self.merchant)),
                ("source".into(), json!("fold")),
            ]
            .into_iter()
            .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::ConnectionService;
    #[tokio::test]
    #[ignore = "isolated Postgres"]
    async fn tenant_scoped_replay_and_private_timeline() {
        let storage = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Finance::initialize(&storage).await.unwrap();
        crate::timeline::Timeline::initialize(&storage)
            .await
            .unwrap();
        let tenant = Uuid::new_v4();
        let other = Uuid::new_v4();
        storage
            .admin
            .execute(stmt(
                "INSERT INTO auth.users(id) VALUES ($1),($2)",
                [tenant.into(), other.into()],
            ))
            .await
            .unwrap();
        let service = ConnectionService::new(storage, &[4; 32], None, None).unwrap();
        let finance = service.finance();
        let instance = finance.instance(tenant).await.unwrap();
        let links = service.module_links();
        let purchase = |id: &str| Posting {
            id: id.into(),
            occurred_at: "2026-12-15T09:00:00Z".parse().unwrap(),
            direction: "debit",
            merchant: "Private merchant".into(),
            amount_minor: 194832,
        };
        assert_eq!(
            finance.ingest(tenant, vec![purchase("one")]).await.unwrap(),
            1
        );
        assert_eq!(
            finance.ingest(tenant, vec![purchase("one")]).await.unwrap(),
            0
        );
        assert!(links.timeline_inputs(tenant).await.unwrap().is_empty());
        let request = || {
            serde_json::from_value(json!({"source":{"module":"finance","instance_id":instance,"export":"activity"},"target_module":"timeline","input":"activity"})).unwrap()
        };
        assert!(links.create(other, request()).await.is_err());
        let link = links.create(tenant, request()).await.unwrap();
        links.deliver().await.unwrap();
        let active = links.timeline_inputs(tenant).await.unwrap();
        let timeline = service.timeline();
        let page = timeline
            .query(tenant, Default::default(), &active)
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        let filtered = timeline
            .query(
                tenant,
                crate::timeline::Query {
                    source: Some(MODULE.into()),
                    ..Default::default()
                },
                &active,
            )
            .await
            .unwrap();
        assert_eq!(filtered, page);
        let now = "2026-12-15T20:00:00Z".parse().unwrap();
        assert_eq!(
            finance.daily_spending(tenant, now, "UTC").await.unwrap(),
            Some(194832)
        );
        assert_eq!(
            finance
                .daily_spending(tenant, now, "Asia/Kolkata")
                .await
                .unwrap(),
            Some(0)
        );
        let selected = || crate::home::Day {
            timezone: "UTC".into(),
            spending: true,
            meetings: true,
        };
        let totals = crate::home::widgets(&service, tenant, now, selected())
            .await
            .unwrap();
        assert_eq!(totals["spending_minor"], 194832);
        assert_eq!(totals["meeting_seconds"], 0);
        assert_eq!(totals["spending_error"], false);
        let foreign = crate::home::widgets(&service, other, now, selected())
            .await
            .unwrap();
        assert!(foreign["spending_minor"].is_null());
        let hidden = crate::home::widgets(
            &service,
            tenant,
            now,
            crate::home::Day {
                spending: false,
                ..selected()
            },
        )
        .await
        .unwrap();
        assert!(hidden["spending_minor"].is_null());
        let event = serde_json::from_value(page["events"][0]["event"]["id"].clone()).unwrap();
        assert_eq!(
            finance.transaction_details(tenant, event).await.unwrap(),
            json!({
                "amount_minor":"194832","currency":"INR","direction":"debit","merchant":"Private merchant","source":"fold"
            })
        );
        assert!(matches!(
            finance.transaction_amounts(tenant, &[]).await,
            Err(StorageError::Invalid(_))
        ));
        assert!(matches!(
            finance.transaction_amounts(tenant, &[event; 51]).await,
            Err(StorageError::Invalid(_))
        ));
        let amounts = finance
            .transaction_amounts(tenant, &[event, event, Uuid::new_v4()])
            .await
            .unwrap();
        assert_eq!(amounts.len(), 1);
        assert_eq!(
            amounts[&event],
            json!({"amount_minor":"194832","currency":"INR","direction":"debit"})
        );
        assert!(
            finance
                .transaction_amounts(other, &[event])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(finance.transaction_details(other, event).await.is_err());
        assert!(!page.to_string().contains("Private merchant"));
        assert!(!page.to_string().contains("194832"));
        assert!(page.to_string().contains("Money out"));
        assert_eq!(
            finance
                .ingest(tenant, vec![purchase("one"), purchase("two")])
                .await
                .unwrap(),
            1
        );
        links.deliver().await.unwrap();
        assert_eq!(
            timeline
                .query(tenant, Default::default(), &active)
                .await
                .unwrap()["events"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(links.timeline_inputs(other).await.unwrap().is_empty());
        links.delete(tenant, link.id).await.unwrap();
        assert_eq!(
            finance.daily_spending(tenant, now, "UTC").await.unwrap(),
            None
        );
        assert!(
            finance
                .transaction_amounts(tenant, &[event])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(finance.transaction_details(tenant, event).await.is_err());
        assert!(links.timeline_inputs(tenant).await.unwrap().is_empty());
    }
}
