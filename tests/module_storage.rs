use sea_orm::{ConnectionTrait, Database};
use serde_json::json;
use uuid::Uuid;
use vox_connections::fixture::{create_playback, playback_data, playback_manifest};
use vox_connections::{
    Create, Delete, Manifest, SourceOrder, Storage, StorageError, Update, Upsert,
};
use vox_core::{ChangeKind, Grant, ScopedStorage, StorageHost};

async fn host() -> StorageHost {
    StorageHost::connect(
        &std::env::var("VOX_STORAGE_ADMIN_URL").expect("disposable Supabase admin URL"),
        &std::env::var("VOX_STORAGE_RUNTIME_URL").expect("disposable Supabase runtime URL"),
    )
    .await
    .unwrap()
}

async fn provision(host: &StorageHost, manifest: &Manifest, tenant: Uuid) -> ScopedStorage {
    host.provision(manifest).await.unwrap();
    host.grant(tenant, &manifest.module, &[Grant::read_write("plays")])
        .await
        .unwrap()
}

fn create(operation_id: Uuid, schema_version: i32, title: &str) -> Create {
    Create {
        operation_id,
        schema_version,
        data: playback_data(title),
    }
}

fn provider(key: &str, order: SourceOrder, title: &str) -> Upsert {
    Upsert {
        schema_version: 1,
        provider_key: key.into(),
        order,
        data: playback_data(title),
    }
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn fixtures_use_the_same_crud_with_account_boundaries_and_revocation() {
    let host = host().await;
    let tenant = Uuid::new_v4();
    let manifest = playback_manifest();
    let spotify = provision(&host, &manifest, tenant).await;
    let other_account = provision(&host, &manifest, tenant).await;
    let other_tenant = provision(&host, &manifest, Uuid::new_v4()).await;
    let internal_manifest = Manifest {
        module: "timeline_fixture".into(),
        ..manifest
    };
    let internal = provision(&host, &internal_manifest, tenant).await;

    let op = Uuid::new_v4();
    let original = create_playback(&spotify, op, "First").await.unwrap();
    assert_eq!(
        create_playback(&spotify, op, "First").await.unwrap(),
        original
    );
    assert_eq!(
        create_playback(&spotify, op, "Different").await,
        Err(StorageError::OperationConflict)
    );
    let id = original.source.record_id;
    let reopened = host.open(tenant, spotify.instance_id()).await.unwrap();
    assert_eq!(
        reopened.get("plays", id).await.unwrap().unwrap().receipt,
        original
    );
    assert!(matches!(
        host.open(Uuid::new_v4(), spotify.instance_id()).await,
        Err(StorageError::Denied)
    ));
    for scope in [&other_account, &other_tenant, &internal] {
        assert!(scope.get("plays", id).await.unwrap().is_none());
        assert_ne!(
            scope
                .create("plays", create(op, 1, "Independent"))
                .await
                .unwrap()
                .source
                .record_id,
            id
        );
    }
    let reader = host
        .grant(
            tenant,
            "spotify",
            &[Grant {
                resource: "plays".into(),
                read: true,
                write: false,
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        reader.create("plays", create(op, 1, "Denied")).await,
        Err(StorageError::Denied)
    );

    let left = Update {
        operation_id: Uuid::new_v4(),
        schema_version: 1,
        expected_revision: 1,
        data: playback_data("Left"),
    };
    let right = Update {
        operation_id: Uuid::new_v4(),
        schema_version: 1,
        expected_revision: 1,
        data: playback_data("Right"),
    };
    let (left, right) = tokio::join!(
        spotify.update("plays", id, left),
        spotify.update("plays", id, right)
    );
    assert!(matches!(
        (&left, &right),
        (Ok(_), Err(StorageError::Conflict)) | (Err(StorageError::Conflict), Ok(_))
    ));
    assert_eq!(
        spotify
            .get("plays", id)
            .await
            .unwrap()
            .unwrap()
            .receipt
            .revision,
        2
    );
    assert_eq!(
        create_playback(&spotify, op, "First").await.unwrap(),
        original
    );
    create_playback(&spotify, Uuid::new_v4(), "Second")
        .await
        .unwrap();
    let first = spotify.list("plays", None, 1).await.unwrap();
    let next = spotify
        .list("plays", first.next_cursor.as_deref(), 1)
        .await
        .unwrap();
    assert_ne!(first.records[0].receipt, next.records[0].receipt);
    assert!(next.next_cursor.is_none());
    assert_eq!(
        spotify.list("plays", None, 0).await,
        Err(StorageError::Invalid(
            "page size must be between 1 and 100".into()
        ))
    );

    let operation_id = Uuid::new_v4();
    let deleted = spotify
        .delete(
            "plays",
            id,
            Delete {
                operation_id,
                expected_revision: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        spotify
            .delete(
                "plays",
                id,
                Delete {
                    operation_id,
                    expected_revision: 2
                }
            )
            .await
            .unwrap(),
        deleted
    );
    assert_eq!(deleted.source, original.source);
    assert!(spotify.get("plays", id).await.unwrap().is_none());
    let changes = spotify.changes("plays").await.unwrap();
    assert_eq!(
        changes
            .iter()
            .filter(|change| change.source == original.source)
            .map(|change| change.kind)
            .collect::<Vec<_>>(),
        [
            ChangeKind::Created,
            ChangeKind::Updated,
            ChangeKind::Deleted,
        ]
    );

    host.revoke(Uuid::new_v4(), spotify.instance_id())
        .await
        .unwrap();
    assert!(host.open(tenant, spotify.instance_id()).await.is_ok());
    host.revoke(tenant, spotify.instance_id()).await.unwrap();
    assert!(matches!(
        host.open(tenant, spotify.instance_id()).await,
        Err(StorageError::Denied)
    ));
    assert_eq!(spotify.get("plays", id).await, Err(StorageError::Denied));
    assert_eq!(
        spotify.list("plays", None, 1).await,
        Err(StorageError::Denied)
    );
    assert_eq!(
        create_playback(&spotify, op, "First").await,
        Err(StorageError::Denied)
    );
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn provider_ordering_handles_replays_fences_and_tombstones() {
    let host = host().await;
    let scope = provision(&host, &playback_manifest(), Uuid::new_v4()).await;
    let first = scope
        .upsert(
            "plays",
            provider("record", SourceOrder::Revision(1), "Song"),
        )
        .await
        .unwrap();
    let replay = scope
        .upsert(
            "plays",
            provider("record", SourceOrder::Revision(5), "Song"),
        )
        .await
        .unwrap();
    assert!(!replay.changed);
    assert_eq!(first.receipt, replay.receipt);
    assert_eq!(
        scope
            .upsert("plays", provider("record", SourceOrder::Revision(4), "Old"))
            .await,
        Err(StorageError::StaleSync)
    );
    assert_eq!(scope.changes("plays").await.unwrap().len(), 1);

    let first_fence = scope.begin_sync().await.unwrap();
    let second_fence = scope.begin_sync().await.unwrap();
    assert!(second_fence > first_fence);
    scope
        .upsert(
            "plays",
            provider("fenced", SourceOrder::Fence(second_fence), "Current"),
        )
        .await
        .unwrap();
    assert_eq!(
        scope
            .upsert(
                "plays",
                provider("fenced", SourceOrder::Fence(first_fence), "Old")
            )
            .await,
        Err(StorageError::StaleSync)
    );

    let id = first.receipt.source.record_id;
    scope
        .delete(
            "plays",
            id,
            Delete {
                operation_id: Uuid::new_v4(),
                expected_revision: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        scope
            .upsert(
                "plays",
                provider("record", SourceOrder::Revision(6), "Late")
            )
            .await,
        Err(StorageError::Deleted)
    );
    assert!(scope.get("plays", id).await.unwrap().is_none());
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn upgrade_is_additive_and_rejects_old_writers() {
    let host = host().await;
    let mut manifest = playback_manifest();
    manifest.module = format!("upgrade_{}", Uuid::new_v4().simple());
    let (one, two) = tokio::join!(host.provision(&manifest), host.provision(&manifest));
    one.unwrap();
    two.unwrap();
    let store = provision(&host, &manifest, Uuid::new_v4()).await;
    let created = store
        .create("plays", create(Uuid::new_v4(), 1, "Old"))
        .await
        .unwrap();

    let mut next = manifest.clone();
    next.resources[0].version = 2;
    let mut field = next.resources[0].fields["title"].clone();
    field.required = false;
    field.nullable = true;
    next.resources[0].fields.insert("album".into(), field);
    host.provision(&next).await.unwrap();
    let id = created.source.record_id;
    assert_eq!(
        store.get("plays", id).await.unwrap().unwrap().data["album"],
        serde_json::Value::Null
    );
    let mut data = playback_data("New");
    data.insert("album".into(), json!("Album"));
    store
        .update(
            "plays",
            id,
            Update {
                operation_id: Uuid::new_v4(),
                schema_version: 2,
                expected_revision: 1,
                data,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .update(
                "plays",
                id,
                Update {
                    operation_id: Uuid::new_v4(),
                    schema_version: 1,
                    expected_revision: 2,
                    data: playback_data("Old")
                }
            )
            .await,
        Err(StorageError::SchemaConflict)
    );
    assert_eq!(
        store.get("plays", id).await.unwrap().unwrap().data["album"],
        "Album"
    );

    next.resources[0].version = 3;
    next.resources[0].fields.remove("title");
    assert!(host.provision(&next).await.is_err());
    assert_eq!(
        store
            .get("plays", id)
            .await
            .unwrap()
            .unwrap()
            .schema_version,
        2
    );
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn an_outbox_failure_rolls_back_the_record_and_receipt() {
    let host = host().await;
    let tenant = Uuid::new_v4();
    let store = provision(&host, &playback_manifest(), tenant).await;
    let db = Database::connect(std::env::var("VOX_STORAGE_ADMIN_URL").unwrap())
        .await
        .unwrap();
    let name = format!("test_{}", tenant.simple());
    db.execute_unprepared(&format!("ALTER TABLE vox_storage.changes ADD CONSTRAINT {name} CHECK (tenant_id <> '{tenant}') NOT VALID")).await.unwrap();
    let operation = Uuid::new_v4();
    let failed = create_playback(&store, operation, "Retry").await;
    db.execute_unprepared(&format!(
        "ALTER TABLE vox_storage.changes DROP CONSTRAINT {name}"
    ))
    .await
    .unwrap();
    assert_eq!(failed, Err(StorageError::Backend));
    assert!(
        store
            .list("plays", None, 10)
            .await
            .unwrap()
            .records
            .is_empty()
    );
    assert!(store.changes("plays").await.unwrap().is_empty());
    create_playback(&store, operation, "Retry").await.unwrap();
    assert_eq!(store.changes("plays").await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn runtime_role_enforces_rls_and_clears_scope_on_pool_reuse() {
    use sea_orm::{ConnectOptions, DbBackend, Statement, TransactionTrait};

    let host = host().await;
    let tenant = Uuid::new_v4();
    let other_tenant = Uuid::new_v4();
    let grant = provision(&host, &playback_manifest(), tenant).await;
    let other = provision(&host, &playback_manifest(), other_tenant).await;
    create_playback(&grant, Uuid::new_v4(), "Visible")
        .await
        .unwrap();
    create_playback(&other, Uuid::new_v4(), "Private")
        .await
        .unwrap();
    let mut options = ConnectOptions::new(std::env::var("VOX_STORAGE_RUNTIME_URL").unwrap());
    options.max_connections(1);
    let db = Database::connect(options).await.unwrap();
    let tx = db.begin().await.unwrap();
    tx.query_one(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT set_config('vox.tenant_id', $1, true), set_config('vox.instance_id', $2, true)",
        [
            tenant.to_string().into(),
            grant.instance_id().to_string().into(),
        ],
    ))
    .await
    .unwrap();

    let visible = tx
        .query_all(Statement::from_string(
            DbBackend::Postgres,
            "SELECT tenant_id, instance_id FROM vox_storage.changes",
        ))
        .await
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].try_get::<Uuid>("", "tenant_id").unwrap(), tenant);
    assert_eq!(
        visible[0].try_get::<Uuid>("", "instance_id").unwrap(),
        grant.instance_id()
    );
    let table = tx
        .query_one(Statement::from_string(
            DbBackend::Postgres,
            "SELECT 'vox_storage.r_' || replace(id::text, '-', '') AS table_name
         FROM vox_storage.resources WHERE module = 'spotify' AND name = 'plays'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<String>("", "table_name")
        .unwrap();
    let titles = tx
        .query_all(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT f_title FROM {table}"),
        ))
        .await
        .unwrap();
    assert_eq!(titles.len(), 1);
    assert_eq!(
        titles[0].try_get::<String>("", "f_title").unwrap(),
        "Visible"
    );
    tx.commit().await.unwrap();

    for table in [
        table.as_str(),
        "vox_storage.changes",
        "vox_storage.bindings",
        "vox_storage.receipts",
    ] {
        assert!(
            db.query_all(Statement::from_string(
                DbBackend::Postgres,
                format!("SELECT * FROM {table}")
            ))
            .await
            .unwrap()
            .is_empty()
        );
    }
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn declared_scalar_types_round_trip_through_postgres() {
    use vox_connections::{Field, FieldType};
    let host = host().await;
    let mut manifest = playback_manifest();
    manifest.module = "scalars_fixture".into();
    for (name, kind) in [
        ("flag", FieldType::Boolean),
        ("count", FieldType::Integer),
        ("price", FieldType::Decimal),
        ("owner", FieldType::Id),
    ] {
        manifest.resources[0].fields.insert(
            name.into(),
            Field {
                kind,
                required: true,
                nullable: false,
                meaning: None,
                choices: Vec::new(),
            },
        );
    }
    let scope = provision(&host, &manifest, Uuid::new_v4()).await;
    let mut data = playback_data("Scalars");
    data.extend(
        json!({
            "flag": false,
            "count": "-9223372036854775808",
            "price": "12345678901234567890.12345678",
            "owner": "05380986-3884-46ec-a245-899810e1158a",
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let saved = scope
        .create(
            "plays",
            Create {
                operation_id: Uuid::new_v4(),
                schema_version: 1,
                data: data.clone(),
            },
        )
        .await
        .unwrap();
    let saved = scope
        .get("plays", saved.source.record_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.data, data);
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn extended_types_round_trip_and_use_the_declared_postgres_types() {
    use sea_orm::{DbBackend, Statement};
    use std::collections::BTreeMap;
    use vox_connections::{Data, Resource};

    let host = host().await;
    let examples = [
        (
            "reading",
            "float",
            "double precision",
            json!(23.45),
            json!(23.45),
        ),
        (
            "day",
            "date",
            "date",
            json!("2024-02-29"),
            json!("2024-02-29"),
        ),
        (
            "clock",
            "time",
            "time without time zone",
            json!("08:30:00.12"),
            json!("08:30:00.120"),
        ),
        (
            "wall_time",
            "local_datetime",
            "timestamp without time zone",
            json!("2026-11-01T01:30:00.123456"),
            json!("2026-11-01T01:30:00.123456"),
        ),
        (
            "elapsed",
            "duration",
            "bigint",
            json!("-09223372036854775808"),
            json!("-9223372036854775808"),
        ),
        (
            "state",
            "choice",
            "text",
            json!("playing"),
            json!("playing"),
        ),
        ("color", "color", "text", json!("#ff8800"), json!("#FF8800")),
        (
            "link",
            "url",
            "text",
            json!("HTTPS://EXAMPLE.COM/track"),
            json!("https://example.com/track"),
        ),
        (
            "email",
            "email",
            "text",
            json!("Listener@example.com"),
            json!("Listener@example.com"),
        ),
        (
            "phone",
            "phone",
            "text",
            json!("+14155550123"),
            json!("+14155550123"),
        ),
        (
            "zone",
            "time_zone",
            "text",
            json!("America/New_York"),
            json!("America/New_York"),
        ),
        (
            "notes",
            "markdown",
            "text",
            json!("## Notes\n**Opening track**"),
            json!("## Notes\n**Opening track**"),
        ),
    ];
    let mut module = playback_manifest();
    module.module = "extended_types_fixture".into();
    let mut fields: BTreeMap<_, _> = examples
        .iter()
        .map(|(name, kind, _, _, _)| {
            (
                *name,
                json!({"type": kind, "required": true, "nullable": false}),
            )
        })
        .collect();
    fields.get_mut("state").unwrap()["choices"] =
        json!([{"id": "playing", "label": "Now playing"}]);
    let resource = serde_json::from_value::<Resource>(json!({
        "name": "plays", "version": 1, "provider_keys": false, "fields": fields
    }))
    .unwrap();
    module.resources = vec![resource];

    let scope = provision(&host, &module, Uuid::new_v4()).await;
    let data = examples
        .iter()
        .map(|(name, _, _, input, _)| ((*name).into(), input.clone()))
        .collect();
    let saved = scope
        .create(
            "plays",
            Create {
                operation_id: Uuid::new_v4(),
                schema_version: 1,
                data,
            },
        )
        .await
        .unwrap();
    let expected: Data = examples
        .iter()
        .map(|(name, _, _, _, expected)| ((*name).into(), expected.clone()))
        .collect();
    let read = scope
        .get("plays", saved.source.record_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.data, expected);
    assert_eq!(
        scope.list("plays", None, 10).await.unwrap().records,
        vec![read]
    );

    let stable = scope
        .update(
            "plays",
            saved.source.record_id,
            Update {
                operation_id: Uuid::new_v4(),
                schema_version: 1,
                expected_revision: 1,
                data: expected.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(stable, saved);
    let mut invalid = expected;
    invalid["day"] = json!("2026-02-29");
    assert!(matches!(
        scope
            .update(
                "plays",
                saved.source.record_id,
                Update {
                    operation_id: Uuid::new_v4(),
                    schema_version: 1,
                    expected_revision: 1,
                    data: invalid
                }
            )
            .await,
        Err(StorageError::Invalid(_))
    ));
    assert_eq!(scope.changes("plays").await.unwrap().len(), 1);

    let db = Database::connect(std::env::var("VOX_STORAGE_ADMIN_URL").unwrap())
        .await
        .unwrap();
    let columns: BTreeMap<String, String> = db
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT column_name, data_type FROM information_schema.columns
         WHERE table_schema = 'vox_storage' AND table_name = (
             SELECT 'r_' || replace(id::text, '-', '') FROM vox_storage.resources
             WHERE module = $1 AND name = 'plays'
         )",
            [module.module.into()],
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.try_get("", "column_name").unwrap(),
                row.try_get("", "data_type").unwrap(),
            )
        })
        .collect();
    for (name, _, pg_type, _, _) in examples {
        assert_eq!(columns[&format!("f_{name}")], pg_type, "{name}");
    }
}

#[tokio::test]
#[ignore = "requires disposable Supabase"]
async fn newly_added_wall_clock_column_round_trips_after_an_upgrade() {
    use vox_connections::Field;

    let host = host().await;
    let mut manifest = playback_manifest();
    manifest.module = format!("time_upgrade_{}", Uuid::new_v4().simple());
    let scope = provision(&host, &manifest, Uuid::new_v4()).await;
    let saved = create_playback(&scope, Uuid::new_v4(), "Track")
        .await
        .unwrap();

    let resource = &mut manifest.resources[0];
    resource.version = 2;
    resource.fields.insert(
        "clock".into(),
        serde_json::from_value::<Field>(json!({
            "type": "time", "required": false, "nullable": true
        }))
        .unwrap(),
    );
    host.provision(&manifest).await.unwrap();

    let id = saved.source.record_id;
    assert_eq!(
        scope.get("plays", id).await.unwrap().unwrap().data["clock"],
        serde_json::Value::Null
    );
    let mut data = playback_data("Track");
    data.insert("clock".into(), json!("23:59:59.999999"));
    let result = scope
        .update(
            "plays",
            id,
            Update {
                operation_id: Uuid::new_v4(),
                schema_version: 2,
                expected_revision: 1,
                data,
            },
        )
        .await
        .unwrap();
    assert_eq!(result.revision, 2);
    assert_eq!(
        scope.get("plays", id).await.unwrap().unwrap().data["clock"],
        "23:59:59.999999"
    );
}
