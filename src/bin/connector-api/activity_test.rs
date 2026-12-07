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
    vox_core::timeline::Timeline::initialize(&storage)
        .await
        .unwrap();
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
        (
            github::manifest(),
            json!({"title":"Refine connectors","occurred_at":"2026-12-06T12:00:00Z","kind":"commit","repository":"vox-suite/vox-core","url":"https://github.com/vox-suite/vox-core/commit/abc","additions":"42","deletions":"7","commit_sha":"abc"}),
        ),
        (
            steam::manifest(),
            json!({"title_id":"440","title":"Team Fortress 2","last_played_at":"2026-12-06T12:00:00Z","play_duration_seconds":"1200","recent_play_duration_seconds":"60"}),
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
        agent: None,
        auth_user_url: auth_url.parse().unwrap(),
        auth_key: "fixture".into(),
        auth_client: reqwest::Client::new(),
    };
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind = server.local_addr().unwrap();
    let address = format!("ws://{bind}/v1/canvas/activity");
    tokio::spawn(async { axum::serve(server, app(state)).await.unwrap() });

    let client = reqwest::Client::new();
    let topology_route = format!("http://{bind}/v1/connector-accounts/topology");
    let topology = |token| client.get(&topology_route).bearer_auth(token).send();
    assert_eq!(
        topology("unsigned").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let observer_topology: serde_json::Value =
        topology("observer").await.unwrap().json().await.unwrap();
    let observer_edges = observer_topology["edges"].as_array().unwrap();
    assert_eq!(observer_edges.len(), 1);
    assert_eq!(observer_edges[0]["from"], "timeline");
    let owner_topology: serde_json::Value = topology("writer").await.unwrap().json().await.unwrap();
    assert_eq!(owner_topology["coverage"], "partial");
    let edges = owner_topology["edges"].as_array().unwrap();
    assert_eq!(edges.len(), connectors.len() + 1);
    let spotify_edge = edges.iter().find(|edge| edge["from"] == "spotify").unwrap();
    assert_eq!(spotify_edge["operations"], json!(["read", "write"]));
    assert_eq!(spotify_edge["resource"], "playback");
    let chat_route = format!("http://{bind}/v1/connector-accounts/agent/chat");
    assert_eq!(
        client
            .post(chat_route)
            .bearer_auth("writer")
            .json(&json!({"message":"Time?"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );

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
        assert_eq!(message["instance_id"], scope.instance_id().to_string());
        assert!(edges.iter().any(|edge| edge["id"] == message["edge_id"]));
        assert_eq!(message["count"], 1);
        assert!(message.get("tenant").is_none());
    }
    let takeout = json!([{
        "products": ["YouTube"],
        "title": "Watched Connector Test",
        "titleUrl": "https://www.youtube.com/watch?v=8gyLR4NfMiI",
        "time": "2025-01-02T04:30:00Z"
    }])
    .to_string();
    let csv =
        "Activity ID,Activity Name,Activity Date,Activity Type\n1,Walk,2025-01-02T04:30:00Z,Walk\n";
    for (provider, contents) in [("youtube", takeout.as_str()), ("strava", csv)] {
        let endpoint = format!("http://{bind}/v1/connector-accounts/{provider}/import");
        assert_eq!(
            client
                .post(&endpoint)
                .bearer_auth("writer")
                .json(&json!({"contents": contents}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let frame = timeout(Duration::from_secs(5), async {
            loop {
                let frame = owner.next().await.unwrap().unwrap();
                let message: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if message["type"] == "canvas_activity" {
                    break message;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(frame["from"], provider);
        assert_eq!(frame["to"], "database");
        assert_eq!(frame["count"], 1);
        let account_route = format!("http://{bind}/v1/connector-accounts");
        timeout(Duration::from_secs(5), async {
            loop {
                let data: serde_json::Value = client
                    .get(&account_route)
                    .bearer_auth("writer")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let account = data["accounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|a| a["provider"] == provider)
                    .unwrap();
                if account["sync_state"] == "succeeded" {
                    assert_eq!(account["sync_counts"]["changed"], 1);
                    break;
                }
                assert_ne!(account["sync_state"], "failed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }
    // Final status frames may follow the record event and never count as edge pulses.
    assert!(
        timeout(Duration::from_millis(400), async {
            loop {
                let frame = owner.next().await.unwrap().unwrap();
                let event: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if event["type"] == "canvas_activity" {
                    break;
                }
            }
        })
        .await
        .is_err()
    );
    assert!(
        timeout(Duration::from_millis(400), observer.next())
            .await
            .is_err()
    );
}
