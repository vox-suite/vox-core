use super::*;
use serde_json::Value;
use tokio::net::TcpListener;

fn write(generation: i64, change: Value) -> Value {
    json!({"operation_id":Uuid::new_v4(),"expected_generation":generation,"change":change})
}
fn note(s: &str) -> Value {
    json!({"content":{"kind":"note","subject":"Atlas","value":s,"aliases":["Project Atlas"]}})
}
fn preference(s: &str) -> Value {
    json!({"content":{"kind":"preference","key":"answer_length","value":s,"apply_automatically":true}})
}

async fn server(owner: Uuid, other: Uuid, enabled: bool) -> String {
    let auth = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_user_url = format!("http://{}/user", auth.local_addr().unwrap())
        .parse()
        .unwrap();
    let mock = Router::new().route(
        "/user",
        get(move |headers: HeaderMap| async move {
            match bearer(&headers).unwrap_or_default() {
                "owner" => Json(json!({"id":owner})).into_response(),
                "other" => Json(json!({"id":other})).into_response(),
                _ => StatusCode::UNAUTHORIZED.into_response(),
            }
        }),
    );
    tokio::spawn(async move { axum::serve(auth, mock).await.unwrap() });
    let storage = StorageHost::connect(
        &env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    vox_core::timeline::Timeline::initialize(&storage)
        .await
        .unwrap();
    vox_core::finance::Finance::initialize(&storage)
        .await
        .unwrap();
    vox_core::meetings::Meetings::initialize(&storage)
        .await
        .unwrap();
    let mut service = ConnectionService::new(storage, &[3; 32], None, None).unwrap();
    if enabled {
        service = service.enable_memory().await.unwrap()
    }
    let state = AppState {
        service: Arc::new(service),
        agent: None,
        gemini: None,
        transcriber: None,
        auth_client: reqwest::Client::new(),
        auth_user_url,
        auth_key: "fixture".into(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/connector-accounts/memory",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app(state)).await.unwrap() });
    url
}
async fn check(req: reqwest::RequestBuilder, status: u16) -> Value {
    let r = req.send().await.unwrap();
    let actual = r.status().as_u16();
    assert_eq!(r.headers()["cache-control"], "no-store");
    let body = r.text().await.unwrap();
    assert_eq!(actual, status, "{body}");
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
#[ignore = "requires isolated Postgres"]
async fn memory_owner_lifecycle() {
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let base = server(owner, other, true).await;
    let replica = server(owner, other, true).await;
    let c = reqwest::Client::new();
    let get = |path: &str| c.get(format!("{base}/{path}")).bearer_auth("owner");
    let post = |path: &str, body: &Value| {
        c.post(format!("{base}/{path}"))
            .bearer_auth("owner")
            .json(body)
    };
    let items = format!("{base}/items");
    check(c.get(&items), 401).await;
    let invalid_rating = json!({"token":"untrusted","rating":"helpful","session_ms":50});
    check(
        c.post(format!("{base}/feedback")).json(&invalid_rating),
        401,
    )
    .await;
    check(post("feedback", &invalid_rating), 403).await;
    check(
        post(
            "feedback",
            &json!({"token":"unknown","rating":"helpful","session_ms":50,"question":"unsafe"}),
        ),
        400,
    )
    .await;
    check(c.get(&items).bearer_auth("unknown"), 401).await;
    assert_eq!(
        check(get("access"), 200).await,
        json!({"enabled":false,"generation":0,"agent_access":false,"supports_origin":true})
    );
    assert_eq!(check(get("items"), 200).await["total"], 0);
    check(
        post(
            "items",
            &write(0, json!({"item":preference("concise"),"origin":"meeting"})),
        ),
        400,
    )
    .await;
    let create = write(0, json!({"item":preference("concise"),"origin":"voice"}));
    let first = check(post("items", &create), 200).await;
    let id = first["id"].as_str().unwrap();
    assert_eq!(first["revision"], 1);
    assert_eq!(first["generation"], 1);
    let path = format!("items/{id}");
    let read = check(c.get(format!("{replica}/{path}")).bearer_auth("owner"), 200).await;
    assert_eq!(read["content"]["value"], "concise");
    assert_eq!(read["origin"], "voice");
    check(c.get(format!("{base}/{path}")).bearer_auth("other"), 404).await;
    assert_eq!(
        check(c.get(&items).bearer_auth("other"), 200).await["total"],
        0
    );
    let replay = check(post("items", &create), 200).await;
    assert_eq!(replay["id"], id);
    assert_eq!(replay["replayed"], true);
    let mut changed = create.clone();
    changed["change"]["item"] = preference("detailed");
    assert_eq!(
        check(post("items", &changed), 409).await["error"],
        "operation_reused"
    );
    assert_eq!(
        check(
            post("items", &write(1, json!({"item":preference("detailed")}))),
            409,
        )
        .await["error"],
        "duplicate_memory"
    );
    check(
        post(
            &path,
            &write(
                1,
                json!({"expected_revision":2,"item":preference("balanced")}),
            ),
        ),
        409,
    )
    .await;
    check(
        post(
            &path,
            &write(1, json!({"expected_revision":1,"item":note("wrong type")})),
        ),
        400,
    )
    .await;
    let update = write(
        1,
        json!({"expected_revision":1,"item":preference("detailed")}),
    );
    let second = check(post(&path, &update), 200).await;
    assert_eq!(second["revision"], 2);
    assert_eq!(check(get(&path), 200).await["content"]["value"], "detailed");
    let delete = write(2, json!({"expected_revision":2}));
    let forget = format!("{path}/forget");
    let receipt = check(post(&forget, &delete), 200).await;
    assert_eq!(receipt["generation"], 3);
    check(get(&path), 404).await;
    assert_eq!(check(post(&forget, &delete), 200).await["replayed"], true);
    assert_eq!(check(post("items", &create), 200).await["replayed"], true);
    assert_eq!(check(get("items"), 200).await["total"], 0);
    let one = write(3, json!({"item":note("Onboarding redesign")}));
    let two = write(3, json!({"item":note("Other initiative")}));
    let (a, b) = tokio::join!(
        post("items", &one).send(),
        c.post(format!("{replica}/items"))
            .bearer_auth("owner")
            .json(&two)
            .send()
    );
    let mut result = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    result.sort();
    assert_eq!(result, [200, 409]);
    check(
        post("items", &write(4, json!({"item":preference("concise")}))),
        200,
    )
    .await;
    let first = check(get("items?limit=1"), 200).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let page = format!("items?after={cursor}&generation=5");
    assert_eq!(
        check(get(&page), 200).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    check(post("access", &write(5, json!({"enabled":true}))), 200).await;
    assert_eq!(
        check(get("access"), 200).await,
        json!({"enabled":true,"generation":6,"agent_access":false,"supports_origin":true})
    );
    check(get(&page), 409).await;
    let api = base.strip_suffix("/memory").unwrap();
    let topology = check(c.get(format!("{api}/topology")).bearer_auth("owner"), 200).await;
    let module = topology["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "memory")
        .unwrap();
    assert_eq!(module["capabilities"].as_array().unwrap().len(), 8);
    assert_eq!(
        module["slots"],
        json!([{"id":"memory_manager","capacity":1}])
    );
    assert!(!topology.to_string().contains("Atlas"));
    assert!(
        topology["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["to"] != "memory")
    );
    check(
        post(
            "reset",
            &write(6, json!({"confirm":false,"expected_count":2})),
        ),
        400,
    )
    .await;
    check(
        post(
            "reset",
            &write(6, json!({"confirm":true,"expected_count":1})),
        ),
        409,
    )
    .await;
    let reset = write(6, json!({"confirm":true,"expected_count":2}));
    assert_eq!(check(post("reset", &reset), 200).await["generation"], 7);
    assert_eq!(check(post("reset", &reset), 200).await["replayed"], true);
    assert_eq!(check(get("items"), 200).await["total"], 0);
    check(
        post("items", &write(6, json!({"item":note("Stale proposal")}))),
        409,
    )
    .await;
    check(
        post(
            "items",
            &write(7, json!({"item":note("password: sensitive")})),
        ),
        400,
    )
    .await;
    check(
        post(
            "items",
            &write(7, json!({"item":note("x"),"tenant_id":other})),
        ),
        400,
    )
    .await;
    check(post("access", &write(7, json!({"enabled":false}))), 200).await;
    assert_eq!(check(get("access"), 200).await["enabled"], false);
    let pending = write(8, json!({"item":note("Remove after rollback")}));
    check(post("items", &pending), 200).await;
    let off = server(owner, other, false).await;
    let api = off.strip_suffix("/memory").unwrap();
    let snapshot = check(c.get(format!("{api}/snapshot")).bearer_auth("owner"), 200).await;
    let module = snapshot["topology"]["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "memory")
        .unwrap();
    assert_eq!(module["capabilities"].as_array().unwrap().len(), 5);
    assert!(!module.to_string().contains("save_memory"));
    let fresh = check(c.get(format!("{api}/topology")).bearer_auth("other"), 200).await;
    assert!(
        fresh["modules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["id"] != "memory")
    );
    check(c.get(format!("{off}/items")).bearer_auth("other"), 404).await;
    assert_eq!(
        check(c.get(format!("{off}/items")).bearer_auth("owner"), 200).await["total"],
        1
    );
    check(
        c.post(format!("{off}/items"))
            .bearer_auth("owner")
            .json(&pending),
        403,
    )
    .await;
    let clear = write(9, json!({"confirm":true,"expected_count":1}));
    check(
        c.post(format!("{off}/reset"))
            .bearer_auth("owner")
            .json(&clear),
        200,
    )
    .await;
    assert_eq!(check(get("items"), 200).await["total"], 0);
}

#[test]
fn memory_requires_an_explicit_supported_general_turn() {
    let mut input: ChatInput = serde_json::from_value(json!({"message":"Hello"})).unwrap();
    assert!(!input.uses_memory());
    input.memory_version = Some(1);
    assert!(!input.uses_memory());
    input.memory_mode = Some("skip".into());
    assert!(!input.uses_memory());
    input.memory_mode = Some("use".into());
    assert!(input.uses_memory());
    input.activity_source = Some(Uuid::new_v4());
    assert!(!input.uses_memory());
    input.activity_source = None;
    input.meetings_only = true;
    assert!(!input.uses_memory());
    input.meetings_only = false;
    input.memory_version = Some(2);
    assert!(!input.uses_memory());
}
