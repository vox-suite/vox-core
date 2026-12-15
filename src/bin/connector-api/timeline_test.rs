use super::*;
use axum::http::HeaderMap;
use tokio::{net::TcpListener, time::timeout};
use vox_core::timeline::Timeline;

#[tokio::test]
#[ignore = "requires the isolated database created by deploy/verify.sh"]
async fn timeline_projection_depends_on_a_live_owned_export_link() {
    let user = Uuid::new_v4();
    let observer = Uuid::new_v4();
    let auth = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_url = format!("http://{}/user", auth.local_addr().unwrap());
    tokio::spawn(async move {
        let identity = Router::new().route(
            "/user",
            get(move |headers: HeaderMap| async move {
                let id = match headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                {
                    Some("Bearer writer") => user,
                    Some("Bearer observer") => observer,
                    _ => return StatusCode::UNAUTHORIZED.into_response(),
                };
                Json(json!({"id": id})).into_response()
            }),
        );
        axum::serve(auth, identity).await.unwrap();
    });
    let storage = StorageHost::connect(
        &env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    Timeline::initialize(&storage).await.unwrap();
    let service = Arc::new(ConnectionService::new(storage, &[0; 32], None, None).unwrap());
    tokio::spawn(Arc::clone(&service).poll_module_links());
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://{}/v1/connector-accounts",
        server.local_addr().unwrap()
    );
    tokio::spawn(async move {
        axum::serve(
            server,
            app(AppState {
                service,
                agent: None,
                gemini: None,
                transcriber: None,
                auth_client: reqwest::Client::new(),
                auth_user_url: auth_url.parse().unwrap(),
                auth_key: "fixture".into(),
            }),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let get = |path: &str, who: &str| client.get(format!("{base}{path}")).bearer_auth(who);
    let post = |path: &str, who: &str, body: serde_json::Value| {
        client
            .post(format!("{base}{path}"))
            .bearer_auth(who)
            .json(&body)
    };
    let read = |response: reqwest::Response| async {
        response
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    let entries = |who: &str| post("/timeline/events/query", who, json!({}));
    assert_eq!(
        read(entries("writer").send().await.unwrap()).await["events"],
        json!([])
    );

    let history = json!([{
        "products": ["YouTube"],
        "title": "Watched Fixture watch",
        "titleUrl": "https://www.youtube.com/watch?v=abcdefghij2",
        "time": "2025-01-02T04:30:00Z"
    }])
    .to_string();
    assert_eq!(
        post("/youtube/import", "writer", json!({"contents": history}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    let instance = timeout(Duration::from_secs(8), async {
        loop {
            let body = read(get("", "writer").send().await.unwrap()).await;
            if let Some(account) = body["accounts"].as_array().unwrap().iter().find(|account| {
                account["provider"] == "youtube" && account["sync_state"] == "succeeded"
            }) {
                break account["instance_id"].clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        read(entries("writer").send().await.unwrap()).await["events"],
        json!([])
    );

    let link_request = json!({
        "source": {"module":"youtube", "instance_id":instance, "export":"activity"},
        "target_module":"timeline", "input":"activity",
    });
    let unauthorized = post("/module-links", "observer", link_request.clone())
        .send()
        .await
        .unwrap();
    assert!(matches!(
        unauthorized.status(),
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
    ));
    let link = read(
        post("/module-links", "writer", link_request)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let link_id = link["id"].as_str().unwrap();
    let snapshot = read(get("/snapshot", "writer").send().await.unwrap()).await;
    assert!(
        snapshot["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|account| { account["instance_id"] == instance })
    );
    assert!(
        snapshot["module_links"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == link_id)
    );
    let graph = &snapshot["topology"];
    assert!(graph["edges"].as_array().unwrap().iter().any(|edge| {
        edge["id"] == link_id
            && edge["from"] == "timeline"
            && edge["to"] == "youtube"
            && edge["operations"] == json!(["read"])
    }));
    timeout(Duration::from_secs(10), async {
        loop {
            let projected = read(entries("writer").send().await.unwrap()).await;
            if projected["events"][0]["event"]["title"] == "Fixture watch" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        read(entries("observer").send().await.unwrap()).await["events"],
        json!([])
    );
    let scoped_entries = |source| {
        client.post(format!("{base}/timeline/events/query"))
        .bearer_auth("writer").json(&json!({"source":source,"start_at":"2025-01-02T00:00:00Z","end_at":"2025-01-03T00:00:00Z"}))
    };
    assert_eq!(
        read(scoped_entries("youtube").send().await.unwrap()).await["events"][0]["event"]["title"],
        "Fixture watch"
    );
    assert_eq!(
        read(scoped_entries("spotify").send().await.unwrap()).await["events"],
        json!([])
    );

    let next_history = json!([{
        "products": ["YouTube"],
        "title": "Watched Fresh watch",
        "titleUrl": "https://www.youtube.com/watch?v=abcdefghij3",
        "time": "2025-01-03T04:30:00Z"
    }])
    .to_string();
    assert_eq!(
        post(
            "/youtube/import",
            "writer",
            json!({"contents": next_history})
        )
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::ACCEPTED
    );
    timeout(Duration::from_secs(10), async {
        loop {
            let projected = read(entries("writer").send().await.unwrap()).await;
            let titles: Vec<_> = projected["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| &row["event"]["title"])
                .collect();
            if titles == [&json!("Fresh watch"), &json!("Fixture watch")] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();

    let response = client
        .delete(format!("{base}/module-links/{link_id}"))
        .bearer_auth("writer")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        read(entries("writer").send().await.unwrap()).await["events"],
        json!([])
    );
    let snapshot = read(get("/snapshot", "writer").send().await.unwrap()).await;
    assert!(
        !snapshot["module_links"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == link_id)
    );
    let graph = &snapshot["topology"];
    assert!(
        !graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["id"] == link_id)
    );

    let manual = read(
        post(
            "/timeline/events",
            "writer",
            json!({
                "title":"Manual entry", "occurred_at":"2025-01-02T04:30:00Z",
                "content":{"severity":"Medium","remove_me":true,"keep_me":"original"}
            }),
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    let manual_id = manual["event"]["id"].as_str().unwrap();
    let patch = |who: &str| {
        client.patch(format!("{base}/timeline/events/{manual_id}"))
        .bearer_auth(who)
        .json(&json!({"content_fields":{"severity":"High","remove_me":null,"needs_response":false}}))
    };
    assert_eq!(
        patch("observer").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        patch("writer").send().await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let records = read(entries("writer").send().await.unwrap()).await;
    assert_eq!(
        records["events"][0]["event"]["content"],
        json!({
            "severity":"High","keep_me":"original","needs_response":false
        })
    );
}
