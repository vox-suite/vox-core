use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use serde_json::json;
use uuid::Uuid;
use vox_connections::{
    Create, Data, Delete, Manifest, Storage, StorageError, Update,
    providers::{playstation, spotify},
};
use vox_core::{Grant, StorageHost, connections::ConnectionService};

#[tokio::test]
#[ignore = "requires the isolated database created by deploy/verify.sh"]
async fn a_connector_can_round_trip_records_without_crossing_tenants() {
    let admin = std::env::var("VOX_TEST_ADMIN_URL").unwrap();
    let runtime = std::env::var("VOX_TEST_RUNTIME_URL").unwrap();
    let host = StorageHost::connect(&admin, &runtime).await.unwrap();
    let db = Database::connect(&admin).await.unwrap();
    let service = ConnectionService::new(
        StorageHost::connect(&admin, &runtime).await.unwrap(),
        &[0; 32],
        None,
        None,
    )
    .unwrap();
    let track: Data = serde_json::from_value(json!({
        "track_id": "track-1",
        "title": "One track",
        "played_at": "2026-12-06T12:00:00Z",
        "artists": ["First artist", "Second artist"],
        "album": null,
        "track_duration_ms": "120000",
        "spotify_url": "https://open.spotify.com/track/track-1"
    }))
    .unwrap();
    let game = serde_json::from_value(json!({
        "title_id": "PPSA12345",
        "title": "One game",
        "platform": "PS5",
        "category": "ps5_native_game",
        "image_url": null,
        "first_played_at": null,
        "last_played_at": "2026-12-06T12:00:00Z",
        "play_duration_seconds": "1200",
        "play_count": "1"
    }))
    .unwrap();
    round_trip(&host, &db, &service, spotify::manifest(), track.clone()).await;
    round_trip(&host, &db, &service, playstation::manifest(), game).await;
    let mut manifest = spotify::manifest();
    manifest.module = "timeline_fixture".into();
    let resource = &manifest.resources[0].name;
    host.provision(&manifest).await.unwrap();
    let mut grant = Grant::read_write(resource);
    grant.delete = true;
    let timeline = host
        .grant(Uuid::new_v4(), &manifest.module, &[grant])
        .await
        .unwrap();
    let receipt = timeline
        .create(
            resource,
            Create {
                operation_id: Uuid::new_v4(),
                schema_version: 1,
                data: track,
            },
        )
        .await
        .unwrap();
    timeline
        .delete(
            resource,
            receipt.source.record_id,
            Delete {
                operation_id: Uuid::new_v4(),
                expected_revision: receipt.revision,
            },
        )
        .await
        .unwrap();
    assert!(
        timeline
            .get(resource, receipt.source.record_id)
            .await
            .unwrap()
            .is_none()
    );
}

async fn round_trip(
    host: &StorageHost,
    db: &DatabaseConnection,
    service: &ConnectionService,
    manifest: Manifest,
    mut data: Data,
) {
    host.provision(&manifest).await.unwrap();
    let resource = &manifest.resources[0].name;
    let tenant = Uuid::new_v4();
    let other = Uuid::new_v4();
    let scoped = host
        .grant(tenant, &manifest.module, &[Grant::read_write(resource)])
        .await
        .unwrap();
    let other_scoped = host
        .grant(other, &manifest.module, &[Grant::read_write(resource)])
        .await
        .unwrap();
    db.execute(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "INSERT INTO vox_connectors.accounts (instance_id, tenant_id, provider, account_id, credentials)
         VALUES ($1, $2, $3, 'fixture', ''::bytea)",
        [scoped.instance_id().into(), tenant.into(), manifest.module.into()],
    ))
    .await
    .unwrap();
    let initial = service.account_statuses(tenant).await.unwrap().remove(0);
    assert!(initial.last_record_change_id.is_none());
    let operation_id = Uuid::new_v4();
    let receipt = scoped
        .create(
            resource,
            Create {
                operation_id,
                schema_version: 1,
                data: data.clone(),
            },
        )
        .await
        .unwrap();
    let written = service.account_statuses(tenant).await.unwrap().remove(0);
    assert!(written.last_record_change_at.is_some());
    assert!(written.last_record_change_id.is_some());
    assert!(written.last_synced_at.is_none());
    assert!(service.account_statuses(other).await.unwrap().is_empty());
    let retry = scoped
        .create(
            resource,
            Create {
                operation_id,
                schema_version: 1,
                data: data.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(receipt, retry);
    let retried = service.account_statuses(tenant).await.unwrap().remove(0);
    assert_eq!(written.last_record_change_id, retried.last_record_change_id);

    let id = receipt.source.record_id;
    assert!(host.open(other, scoped.instance_id()).await.is_err());
    assert!(other_scoped.get(resource, id).await.unwrap().is_none());
    let reopened = host.open(tenant, scoped.instance_id()).await.unwrap();
    let stored = reopened.get(resource, id).await.unwrap().unwrap();
    assert_eq!(stored.data, data);
    assert_eq!(
        reopened
            .list(resource, None, 10)
            .await
            .unwrap()
            .records
            .len(),
        1
    );

    data.insert("title".into(), json!("Updated title"));
    let updated = reopened
        .update(
            resource,
            id,
            Update {
                operation_id: Uuid::new_v4(),
                schema_version: 1,
                expected_revision: receipt.revision,
                data: data.clone(),
            },
        )
        .await
        .unwrap();
    let changed = service.account_statuses(tenant).await.unwrap().remove(0);
    assert_ne!(changed.last_record_change_id, written.last_record_change_id);
    assert_eq!(
        reopened.get(resource, id).await.unwrap().unwrap().data,
        data
    );
    let deletion = reopened
        .delete(
            resource,
            id,
            Delete {
                operation_id: Uuid::new_v4(),
                expected_revision: updated.revision,
            },
        )
        .await;
    assert!(matches!(deletion, Err(StorageError::Denied)));
    assert_eq!(
        reopened.get(resource, id).await.unwrap().unwrap().data,
        data
    );
    assert_eq!(service.storage_edges(tenant).await.unwrap().len(), 1);
    host.revoke(tenant, reopened.instance_id()).await.unwrap();
    assert!(matches!(
        reopened.get(resource, id).await,
        Err(StorageError::Denied)
    ));
    assert!(service.storage_edges(tenant).await.unwrap().is_empty());
}
