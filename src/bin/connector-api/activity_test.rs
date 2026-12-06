use super::*;
use axum::http::HeaderMap;
use futures_util::StreamExt;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};
use vox_connections::{SourceOrder, Storage, Upsert};
use vox_core::Grant;

#[tokio::test]
#[ignore = "requires the isolated database created by deploy/verify.sh"]
async fn activity_socket_routes_committed_writes_only_to_the_owning_tenant() {
    let user = Uuid::new_v4();
    let other = Uuid::new_v4();
    let identity = Router::new().route(
        "/user",
        get(move |headers: HeaderMap| async move {
            let id = match headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
            {
                Some("Bearer writer") => user,
                Some("Bearer observer") => other,
                _ => return StatusCode::UNAUTHORIZED.into_response(),
            };
            Json(json!({ "id": id })).into_response()
        }),
    );
    let auth = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_url = format!("http://{}/user", auth.local_addr().unwrap());
    tokio::spawn(async { axum::serve(auth, identity).await.unwrap() });

    let admin = env::var("VOX_TEST_ADMIN_URL").unwrap();
    let runtime = env::var("VOX_TEST_RUNTIME_URL").unwrap();
    let storage = StorageHost::connect(&admin, &runtime).await.unwrap();
    let spotify = spotify::manifest();
    let playstation = playstation::manifest();
    let mut connectors = Vec::new();
    for (manifest, data) in [
        (
            spotify,
            json!({"track_id":"track-1","title":"Song","played_at":"2026-12-06T12:00:00Z","artists":["Artist"],"album":null,"track_duration_ms":"120000","spotify_url":"https://open.spotify.com/track/track-1"}),
        ),
        (
            playstation,
            json!({"title_id":"PPSA12345","title":"Game","platform":"PS5","category":"ps5_native_game","image_url":null,"first_played_at":null,"last_played_at":"2026-12-06T12:00:00Z","play_duration_seconds":"1200","play_count":"1"}),
        ),
    ] {
        storage.provision(&manifest).await.unwrap();
        let resource = manifest.resources[0].name.clone();
        let scope = storage
            .grant(user, &manifest.module, &[Grant::read_write(&resource)])
            .await
            .unwrap();
        connectors.push((manifest.module, resource, scope, data));
    }
    let state = AppState {
        service: Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap()),
        auth_user_url: auth_url.parse().unwrap(),
        auth_key: "fixture".into(),
        auth_client: reqwest::Client::new(),
    };
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("ws://{}/v1/canvas/activity", server.local_addr().unwrap());
    tokio::spawn(async { axum::serve(server, app(state)).await.unwrap() });

    let Err(tokio_tungstenite::tungstenite::Error::Http(response)) =
        connect_async(address.as_str()).await
    else {
        panic!("unsigned WebSocket should be refused");
    };
    assert_eq!(response.status().as_u16(), 401);
    let request = |token| {
        let mut req = address.clone().into_client_request().unwrap();
        req.headers_mut().insert("Authorization", token);
        req
    };
    let (mut owner, _) = connect_async(request("Bearer writer".parse().unwrap()))
        .await
        .unwrap();
    let (mut observer, _) = connect_async(request("Bearer observer".parse().unwrap()))
        .await
        .unwrap();

    for (module, resource, scope, data) in connectors {
        let fence = scope.begin_sync().await.unwrap();
        let data: vox_connections::Data = serde_json::from_value(data).unwrap();
        let write = || Upsert {
            schema_version: 1,
            provider_key: "fixture".into(),
            order: SourceOrder::Fence(fence),
            data: data.clone(),
        };
        assert!(scope.upsert(&resource, write()).await.unwrap().changed);
        assert!(!scope.upsert(&resource, write()).await.unwrap().changed);
        let frame = timeout(Duration::from_secs(3), owner.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let message: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(message["type"], "canvas_activity");
        assert_eq!(message["from"], module);
        assert_eq!(message["to"], "database");
        assert_eq!(message["operation"], "storage.write");
        assert_eq!(message["count"], 1);
        assert!(message.get("tenant").is_none());
    }
    assert!(
        timeout(Duration::from_millis(400), owner.next())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(400), observer.next())
            .await
            .is_err()
    );
}
