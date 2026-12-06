use serde_json::json;
use uuid::Uuid;
use vox_connections::{
    Create, Data, Delete, Manifest, Storage, Update,
    providers::{playstation, spotify},
};
use vox_core::{Grant, StorageHost};

#[tokio::test]
#[ignore = "requires the isolated database created by deploy/verify.sh"]
async fn a_connector_can_round_trip_records_without_crossing_tenants() {
    let admin = std::env::var("VOX_TEST_ADMIN_URL").unwrap();
    let runtime = std::env::var("VOX_TEST_RUNTIME_URL").unwrap();
    let host = StorageHost::connect(&admin, &runtime).await.unwrap();
    let track = serde_json::from_value(json!({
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
    round_trip(&host, spotify::manifest(), track).await;
    round_trip(&host, playstation::manifest(), game).await;
}

async fn round_trip(host: &StorageHost, manifest: Manifest, mut data: Data) {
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
    assert_eq!(
        reopened.get(resource, id).await.unwrap().unwrap().data,
        data
    );
    reopened
        .delete(
            resource,
            id,
            Delete {
                operation_id: Uuid::new_v4(),
                expected_revision: updated.revision,
            },
        )
        .await
        .unwrap();
    assert!(reopened.get(resource, id).await.unwrap().is_none());
}
