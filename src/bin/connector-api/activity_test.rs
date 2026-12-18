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
    let (user, _, auth_url, storage) = activity_fixture().await;
    vox_core::meetings::Meetings::initialize(&storage)
        .await
        .unwrap();
    vox_core::finance::Finance::initialize(&storage)
        .await
        .unwrap();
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
        connectors.push((
            manifest.module,
            resource,
            manifest.resources[0].version,
            scope,
            data,
        ));
    }
    let state = AppState {
        service: Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap()),
        agent: None,
        gemini: None,
        transcriber: None,
        auth_user_url: auth_url.parse().unwrap(),
        auth_key: "fixture".into(),
        auth_client: reqwest::Client::new(),
    };
    let projection_worker = Arc::clone(&state.service);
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
    let observer_edges: Vec<_> = observer_topology["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["kind"] == "storage")
        .collect();
    assert_eq!(observer_edges.len(), 3);
    assert!(observer_edges.iter().any(|edge| edge["from"] == "finance"));
    assert!(observer_edges.iter().any(|edge| edge["from"] == "timeline"));
    for name in ["finance", "meetings", "timeline"] {
        let module = observer_topology["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == name)
            .unwrap();
        let binding = observer_edges.iter().find(|e| e["from"] == name).unwrap();
        assert_eq!(
            module["instance_id"], binding["instance_id"],
            "{name} storage binding"
        );
    }
    let observer_meetings = observer_edges
        .iter()
        .find(|edge| edge["from"] == "meetings")
        .unwrap();
    let owner_topology: serde_json::Value = topology("writer").await.unwrap().json().await.unwrap();
    assert_eq!(owner_topology["coverage"], "partial");
    let edges: Vec<_> = owner_topology["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["kind"] == "storage")
        .collect();
    assert_eq!(edges.len(), connectors.len() + 3);
    let owner_meetings = edges
        .iter()
        .find(|edge| edge["from"] == "meetings")
        .unwrap();
    assert_ne!(owner_meetings["id"], observer_meetings["id"]);
    let spotify_edge = edges.iter().find(|edge| edge["from"] == "spotify").unwrap();
    assert_eq!(spotify_edge["operations"], json!(["read", "write"]));
    assert_eq!(spotify_edge["resource"], "playback");
    let contract_url = format!("http://{bind}/v1/connector-accounts/spotify/contract");
    let update_contract = |tools: serde_json::Value, sync: bool| {
        client
            .post(&contract_url)
            .bearer_auth("writer")
            .json(&json!({"orchestrator": tools, "sync_to_database": sync}))
            .send()
    };
    assert_eq!(
        update_contract(json!(["sync_songs_played"]), true)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        update_contract(json!([]), false).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let spotify_contract = |graph: serde_json::Value| {
        graph["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|module| module["id"] == "spotify")
            .unwrap()["contract"]
            .clone()
    };
    assert_eq!(
        spotify_contract(topology("writer").await.unwrap().json().await.unwrap()),
        json!({"orchestrator": [], "sync_to_database": false})
    );
    assert_eq!(
        spotify_contract(topology("observer").await.unwrap().json().await.unwrap()),
        json!({"orchestrator": ["get_songs_played"], "sync_to_database": true})
    );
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

    for (module, resource, version, scope, data) in connectors {
        let fence = scope.begin_sync().await.unwrap();
        let data: vox_connections::Data = serde_json::from_value(data).unwrap();
        let write = || Upsert {
            schema_version: version,
            provider_key: "fixture".into(),
            order: SourceOrder::Fence(fence),
            data: data.clone(),
        };
        assert!(scope.upsert(&resource, write()).await.unwrap().changed);
        assert!(!scope.upsert(&resource, write()).await.unwrap().changed);
        let message: serde_json::Value = timeout(Duration::from_secs(3), async {
            loop {
                let frame = owner.next().await.unwrap().unwrap();
                let message: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if message["type"] == "canvas_activity" && message["from"] == module {
                    break message;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(message["type"], "canvas_activity");
        assert_eq!(message["from"], module);
        assert_eq!(message["to"], "database");
        assert_eq!(message["operation"], "storage.write");
        assert_eq!(message["instance_id"], scope.instance_id().to_string());
        assert!(edges.iter().any(|edge| edge["id"] == message["edge_id"]));
        assert_eq!(message["count"], 1);
        assert!(message.get("tenant").is_none());

        if module == spotify::MODULE {
            let playback_event = |listener: serde_json::Value| {
                json!({
                    "type": "connector_event",
                    "module": "spotify",
                    "capability": "emit_songs_played_event",
                    "listener": listener,
                })
            };
            let frame = timeout(Duration::from_secs(3), owner.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap(),
                playback_event(json!(null)),
            );

            let api = format!("http://{bind}/v1/connector-accounts");
            let timeline = || {
                client
                    .post(format!("{api}/timeline/events/query"))
                    .bearer_auth("writer")
                    .json(&json!({"source":"spotify"}))
                    .send()
            };
            let before: serde_json::Value = timeline()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(before["events"], json!([]));
            client.post(format!("{api}/module-links"))
                .bearer_auth("writer")
                .json(&json!({
                    "source": {"module":"spotify", "instance_id":scope.instance_id(), "export":"activity"},
                    "target_module":"timeline", "input":"activity",
                }))
                .send().await.unwrap().error_for_status().unwrap();
            let graph: serde_json::Value = topology("writer").await.unwrap().json().await.unwrap();
            assert!(graph["edges"].as_array().unwrap().iter().any(|edge| {
                edge["from"] == "spotify"
                    && edge["to"] == "timeline"
                    && edge["kind"] == "event_delivery"
                    && edge["source_capability"] == "emit_songs_played_event"
                    && edge["operations"] == json!(["publish"])
            }));
            let saved = scope
                .upsert(
                    &resource,
                    Upsert {
                        provider_key: "another-play".into(),
                        ..write()
                    },
                )
                .await
                .unwrap();
            tokio::spawn(Arc::clone(&projection_worker).poll_module_links());
            timeout(Duration::from_secs(8), async {
                let emitted = playback_event(json!(null));
                let delivered = playback_event(json!("timeline"));
                let mut saw_emit = false;
                loop {
                    let frame = owner.next().await.unwrap().unwrap();
                    let message: serde_json::Value =
                        serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    saw_emit |= message == emitted;
                    if message == delivered {
                        let response: serde_json::Value = timeline()
                            .await
                            .unwrap()
                            .error_for_status()
                            .unwrap()
                            .json()
                            .await
                            .unwrap();
                        if response["events"].as_array().unwrap().iter().any(|entry| {
                            entry["evidence"][0]["source_record_id"]
                                == saved.receipt.source.record_id.to_string()
                        }) {
                            assert!(saw_emit);
                            assert_eq!(response["events"].as_array().unwrap().len(), 2);
                            break;
                        }
                    }
                }
            })
            .await
            .unwrap();
        }
    }
    let takeout = json!([{
        "products": ["YouTube"],
        "title": "Watched Connector Test",
        "titleUrl": "https://www.youtube.com/watch?v=8gyLR4NfMiI",
        "time": "2025-01-02T04:30:00Z"
    }])
    .to_string();
    let provider = "youtube";
    let import = "import_youtube_takeout";
    let read = "get_videos_watched";
    let project = "format_watch_history";
    let named_url = |function: &str| {
        format!("http://{bind}/v1/connector-accounts/{provider}/functions/{function}")
    };
    assert_eq!(
        client
            .post(named_url(import))
            .bearer_auth("writer")
            .json(&json!({"contents": takeout}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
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
    let instance = timeout(Duration::from_secs(5), async {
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
                break account["instance_id"].clone();
            }
            assert_ne!(account["sync_state"], "failed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let request = |token: &str, function: &str| {
        client
            .post(named_url(function))
            .bearer_auth(token)
            .json(&json!({"instance_id":instance}))
    };
    assert_eq!(
        request("observer", read).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let page: serde_json::Value = request("writer", read)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["records"].as_array().unwrap().len(), 1);
    assert!(page["records"][0]["data"]["title"].is_string());
    let projection: serde_json::Value = request("writer", project)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(projection["schema"], vox_connections::ACTIVITY_SCHEMA);
    assert_eq!(projection["records"][0].as_object().unwrap().len(), 2);
    let trace = timeout(Duration::from_secs(2), async {
        loop {
            let frame = owner.next().await.unwrap().unwrap();
            let value: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if value["type"] == "agent_trace" && value["capability"] == project {
                break value;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        trace,
        json!({"type":"agent_trace", "phase":"invoke", "module":provider, "capability":project, "from_agent":false})
    );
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

async fn activity_fixture() -> (Uuid, Uuid, String, StorageHost) {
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
    (user, other, auth_url, storage)
}

#[tokio::test]
#[ignore = "requires isolated Postgres"]
async fn webtransport_authenticates_and_reports_committed_tasks() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use vox_core::tasks::{Create, Tasks};
    use wtransport::{ClientConfig, Endpoint, Identity, ServerConfig, endpoint::ConnectOptions};
    let (owner, other, auth_url, storage) = activity_fixture().await;
    Tasks::initialize(&storage).await.unwrap();
    let state = AppState {
        service: Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap()),
        agent: None,
        gemini: None,
        transcriber: None,
        auth_user_url: auth_url.parse().unwrap(),
        auth_key: "fixture".into(),
        auth_client: reqwest::Client::new(),
    };
    let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
    let hash = identity.certificate_chain().as_slice()[0].hash();
    let server = Endpoint::server(
        ServerConfig::builder()
            .with_bind_address("127.0.0.1:0".parse().unwrap())
            .with_identity(identity)
            .build(),
    )
    .unwrap();
    let url = format!(
        "https://{}/v1/canvas/activity",
        server.local_addr().unwrap()
    );
    let client = Endpoint::client(
        ClientConfig::builder()
            .with_bind_default()
            .with_server_certificate_hashes([hash])
            .build(),
    )
    .unwrap();
    let server = tokio::spawn(activity_socket::serve_http3(state.clone(), server));
    let connect = |token: &str| {
        client.connect(
            ConnectOptions::builder(&url)
                .add_header("authorization", format!("Bearer {token}"))
                .build(),
        )
    };
    assert!(connect("invalid").await.is_err());
    let connection = connect("writer").await.unwrap();
    let mut lines = BufReader::new(connection.accept_uni().await.unwrap()).lines();
    assert_eq!(lines.next_line().await.unwrap().unwrap(), "");
    for tenant in [other, owner] {
        state
            .service
            .tasks()
            .create(
                tenant,
                Create {
                    title: "private fixture".into(),
                    description: None,
                    due: chrono::Utc::now(),
                    request_id: Uuid::new_v4(),
                },
            )
            .await
            .unwrap();
    }
    let line = timeout(Duration::from_secs(3), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!line.contains("private fixture"));
    let event: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["type"], "canvas_activity");
    assert_eq!(event["from"], "tasks");
    assert_eq!(event["to"], "database");
    assert_eq!(event["operation"], "storage.write");
    assert_eq!(event["count"], 1);
    assert!(
        timeout(Duration::from_millis(400), lines.next_line())
            .await
            .is_err()
    );
    server.abort();
}
