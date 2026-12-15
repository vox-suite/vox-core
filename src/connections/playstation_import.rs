use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use vox_connections::{
    ACTIVITY_SCHEMA, ActivityFields, ConnectorFunction, Data, Export, Field, FieldType,
    FunctionOperation, ModelAccess, ModuleFunction, ModuleSpec, RegisteredFunction, Resource,
    Result, SourceOrder, Storage, StorageAccess, StorageError, Upsert,
    providers::{SyncReport, playstation},
};

pub(crate) const RESOURCE: &str = "gameplay_sessions";
pub(crate) const EXPORT: &str = "gameplay";
const VERSION: i32 = 1;
const MAX_SESSIONS: usize = 50_000;

pub(crate) struct ImportGameplay;
impl ModuleFunction for ImportGameplay {
    const MODULE: &'static str = playstation::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "import_playstation_gameplay",
        label: "Import gameplay",
        icon: "upload",
        purpose: "Import gameplay from a Sony data export into Timeline",
        operation: FunctionOperation::Import,
        resource: Some(RESOURCE),
        input_schema: "vox.connector_import.v1",
        output_schema: "vox.connector_accepted.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}

pub(crate) struct EmitGameplay;
impl ModuleFunction for EmitGameplay {
    const MODULE: &'static str = playstation::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "emit_playstation_gameplay",
        label: "Publish gameplay to Timeline",
        icon: "history",
        purpose: "Publish an imported gameplay session",
        operation: FunctionOperation::Emit,
        resource: Some(RESOURCE),
        input_schema: "vox.record_committed.v1",
        output_schema: "vox.record_change.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}

static FUNCTIONS: LazyLock<Vec<RegisteredFunction>> = LazyLock::new(|| {
    let mut functions = playstation::module_spec().functions.to_vec();
    functions.extend([
        RegisteredFunction::new(&ImportGameplay),
        RegisteredFunction::new(&EmitGameplay),
        RegisteredFunction::new(&super::playstation_history::EmitPlaytime),
    ]);
    functions
});

pub(super) fn spec() -> ModuleSpec {
    let mut spec = playstation::module_spec();
    spec.functions = &FUNCTIONS;
    spec.resources.push(Resource {
        name: RESOURCE.into(),
        version: VERSION,
        provider_keys: true,
        fields: [
            ("title", FieldType::Text, true),
            ("started_at", FieldType::Instant, true),
            ("ended_at", FieldType::Instant, false),
            ("platform", FieldType::Text, false),
        ]
        .into_iter()
        .map(|(name, kind, required)| {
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
        .collect(),
    });
    spec.storage.push(StorageAccess {
        resource: RESOURCE.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Store imported Sony gameplay sessions",
    });
    spec.exports.push(Export {
        id: EXPORT,
        resource: RESOURCE.into(),
        schema: ACTIVITY_SCHEMA,
        fields: vec!["title", "started_at", "ended_at", "platform"],
        purpose: "Show imported gameplay on Timeline",
        activity: Some(ActivityFields {
            title: "title",
            timestamp: "started_at",
        }),
    });
    super::playstation_history::declare(&mut spec);
    spec
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Session {
    title: String,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    platform: Option<String>,
}

pub(super) fn parse(contents: &str) -> Result<Vec<Session>> {
    let sessions: Vec<Session> = serde_json::from_str(contents)
        .map_err(|_| StorageError::Invalid("Invalid PlayStation gameplay data".into()))?;
    if sessions.is_empty() || sessions.len() > MAX_SESSIONS {
        return Err(StorageError::Invalid(
            "Import must contain between 1 and 50,000 gameplay sessions".into(),
        ));
    }
    if sessions.iter().any(|session| {
        let title = session.title.trim();
        title.is_empty()
            || title.chars().count() > 240
            || session
                .ended_at
                .is_some_and(|end| end <= session.started_at)
            || session
                .platform
                .as_deref()
                .is_some_and(|platform| platform != "PS5")
    }) {
        return Err(StorageError::Invalid(
            "Invalid PlayStation gameplay row".into(),
        ));
    }
    Ok(sessions)
}

impl ImportGameplay {
    pub(super) async fn invoke(
        &self,
        storage: &impl Storage,
        sessions: Vec<Session>,
    ) -> Result<SyncReport> {
        let mut report = SyncReport {
            fetched: sessions.len(),
            ..Default::default()
        };
        for session in sessions {
            let title = session.title.trim();
            let key = json!([
                title,
                session.started_at,
                session.ended_at,
                session.platform
            ]);
            let provider_key = format!("{:x}", Sha256::digest(key.to_string()));
            let mut data = Data::from_iter([
                ("title".into(), json!(title)),
                ("started_at".into(), json!(session.started_at)),
            ]);
            if let Some(end) = session.ended_at {
                data.insert("ended_at".into(), json!(end));
            }
            if let Some(platform) = session.platform {
                data.insert("platform".into(), json!(platform));
            }
            let saved = storage
                .upsert(
                    RESOURCE,
                    Upsert {
                        schema_version: VERSION,
                        provider_key,
                        order: SourceOrder::Revision(1),
                        data,
                    },
                )
                .await?;
            if saved.changed {
                report.changed += 1;
            } else {
                report.skipped += 1;
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use uuid::Uuid;

    use super::*;
    use crate::{
        StorageHost,
        connections::{ConnectionService, Provider},
        module_links::LinkRequest,
        timeline::{Query, Timeline},
    };

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn synced_playstation_games_preserve_observed_playtime_history() {
        let storage = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Timeline::initialize(&storage).await.unwrap();
        let service = ConnectionService::new(storage, &[0; 32], None, None).unwrap();
        let tenant = Uuid::new_v4();
        let account = service
            .save_account(
                tenant,
                Provider::PlayStation,
                vox_connections::providers::LinkedAccount {
                    account: vox_connections::providers::Account {
                        id: "12345".into(),
                        display_name: Some("PSN fixture".into()),
                    },
                    tokens: vox_connections::providers::Tokens {
                        access_token: "fixture-access".into(),
                        refresh_token: "fixture-refresh".into(),
                        expires_in: 3600,
                        refresh_expires_in: None,
                    },
                },
                None,
            )
            .await
            .unwrap();
        let links = service.module_links();
        let link = links
            .create(
                tenant,
                LinkRequest::playstation_timeline(
                    account.instance_id,
                    super::super::playstation_history::EXPORT,
                ),
            )
            .await
            .unwrap();
        let scoped = service
            .storage
            .open(tenant, account.instance_id)
            .await
            .unwrap();
        for (revision, played_at, total, expected) in [
            (1, "2026-12-07T12:30:00Z", "18000", 1),
            (2, "2026-12-08T12:30:00Z", "19800", 2),
            (3, "2026-12-09T12:30:00Z", "17000", 2),
            (4, "2026-12-10T12:30:00Z", "19800", 2),
        ] {
            let data = serde_json::from_value(json!({
                "title_id": "PPSA00001",
                "title": "Astro Bot",
                "platform": "PS5",
                "category": "ps5_native_game",
                "last_played_at": played_at,
                "play_duration_seconds": total
            }))
            .unwrap();
            scoped
                .upsert(
                    playstation::GAMES,
                    Upsert {
                        schema_version: 1,
                        provider_key: "12345:PPSA00001".into(),
                        order: SourceOrder::Revision(revision),
                        data,
                    },
                )
                .await
                .unwrap();
            super::super::playstation_history::capture(&scoped)
                .await
                .unwrap();
            super::super::playstation_history::capture(&scoped)
                .await
                .unwrap();
            links.deliver().await.unwrap();
            let page = service
                .timeline()
                .query(tenant, Query::default(), &[link.id])
                .await
                .unwrap();
            let events = page["events"].as_array().unwrap();
            assert_eq!(events.len(), expected);
            let event = &events[0]["event"];
            assert_eq!(event["title"], "Astro Bot");
            assert!(event["ended_at"].is_null());
            assert_eq!(
                event["content"]["duration_seconds"],
                if expected == 1 { 18000 } else { 1800 }
            );
            assert_eq!(
                events[expected - 1]["event"]["occurred_at"],
                "2026-12-07T12:30:00Z"
            );
            assert!(event["content"].get("total_seconds").is_none());
        }
    }

    #[tokio::test]
    #[ignore = "requires the isolated database created by deploy/verify.sh"]
    async fn playstation_import_projects_sessions_without_sony_credentials() {
        let storage = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Timeline::initialize(&storage).await.unwrap();
        let service = Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap());
        let tenant = Uuid::new_v4();
        let contents = json!([
            {
                "title": "Astro Bot",
                "started_at": "2026-12-07T12:30:00Z",
                "ended_at": "2026-12-07T13:00:00Z",
                "platform": "PS5"
            },
            {
                "title": "Astro Bot",
                "started_at": "2026-12-07T14:00:00Z",
                "platform": "PS5"
            }
        ])
        .to_string();
        let providers = service.provider_availability();
        assert_eq!(providers["playstation"], false);
        let (catalog, _) = crate::module_catalog(providers, false, Uuid::new_v4());
        let node = catalog
            .iter()
            .find(|module| module["id"] == "playstation")
            .unwrap();
        assert_eq!(node["available"], true);
        assert!(node["setup"].is_null());
        assert!(
            node["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|function| {
                    function["id"] == EmitGameplay::FUNCTION.id
                        && function["event_export"] == EXPORT
                })
        );
        assert!(
            service
                .start_import(tenant, Provider::PlayStation, "[]".into())
                .await
                .is_err()
        );
        assert!(service.list_accounts(tenant).await.unwrap().is_empty());

        for expected in [2, 0] {
            service
                .invoke_connector_function(
                    tenant,
                    Provider::PlayStation,
                    ImportGameplay::FUNCTION.id,
                    json!({ "contents": contents }),
                )
                .await
                .unwrap();
            let account = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let account = service.account_statuses(tenant).await.unwrap().remove(0);
                    match account.sync_state.as_str() {
                        "running" => tokio::time::sleep(Duration::from_millis(25)).await,
                        "succeeded" => break account,
                        state => {
                            panic!("unexpected import state: {state}: {:?}", account.sync_error)
                        }
                    }
                }
            })
            .await
            .unwrap();
            let counts = serde_json::to_value(account.sync_counts).unwrap();
            assert_eq!(counts["changed"], expected);
            let links = service.module_links().list(tenant).await.unwrap();
            assert_eq!(links.len(), 1);
            service.module_links().deliver().await.unwrap();
            let page = service
                .timeline()
                .query(tenant, Query::default(), &[links[0].id])
                .await
                .unwrap();
            let events = page["events"].as_array().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["event"]["title"], "Astro Bot");
            assert!(events[0]["event"]["ended_at"].is_null());
            assert_eq!(events[1]["event"]["ended_at"], "2026-12-07T13:00:00Z");
            let other = service
                .timeline()
                .query(Uuid::new_v4(), Query::default(), &[links[0].id])
                .await
                .unwrap();
            assert!(other["events"].as_array().unwrap().is_empty());
        }
    }
}
