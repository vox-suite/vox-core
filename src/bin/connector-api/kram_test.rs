use super::*;
use aws_lc_rs::kem::{DecapsulationKey, ML_KEM_768};
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::net::TcpListener;

#[tokio::test]
#[ignore = "isolated Postgres"]
async fn kram_http() {
    let owner = Uuid::new_v4();
    let auth = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_user_url = format!("http://{}/user", auth.local_addr().unwrap())
        .parse()
        .unwrap();
    let mock = Router::new().route(
        "/user",
        get(move || async move { Json(json!({"id":owner})) }),
    );
    tokio::spawn(async move { axum::serve(auth, mock).await.unwrap() });
    let storage = StorageHost::connect(
        &env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    vox_core::kram::initialize(&storage).await.unwrap();
    let secret = DecapsulationKey::generate(&ML_KEM_768).unwrap();
    let public = STANDARD.encode(
        secret
            .encapsulation_key()
            .unwrap()
            .key_bytes()
            .unwrap()
            .as_ref(),
    );
    let service = ConnectionService::new(storage, &[7; 32], None, None)
        .unwrap()
        .with_kram_key(&public, &[7; 32])
        .unwrap();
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
        "http://{}/v1/connector-accounts/kram",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app(state)).await.unwrap() });
    let client = reqwest::Client::new();
    let actions = format!("{url}/actions");
    let ticket = client
        .post(format!("{url}/ticket"))
        .bearer_auth("fixture")
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let widget = ticket["ticket"].as_str().unwrap();
    let list = || client.get(&actions).header("x-vox-widget", widget).send();
    assert_eq!(
        list()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap(),
        json!({"actions":[]})
    );
    let id = Uuid::new_v4();
    let action =
        json!({"add":{"id":id,"name":"Pages","mode":"count","icon":"book","why":"Quiet time"}});
    assert_eq!(
        client
            .post(&actions)
            .header("x-vox-widget", widget)
            .json(&action)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let add = || {
        client
            .post(&actions)
            .bearer_auth("fixture")
            .json(&action)
            .send()
    };
    let (one, two) = tokio::join!(add(), add());
    for r in [one, two] {
        assert_eq!(r.unwrap().status(), StatusCode::OK);
    }
    let mut entry = json!({"action_id":id,"operation_id":Uuid::new_v4(),"value":15,"occurred_at":"2025-03-02T23:56:00Z","time_zone":"Asia/Kolkata","source":"mac_widget"});
    let finish = format!("{url}/finish");
    for _ in 0..2 {
        assert_eq!(
            client
                .post(&finish)
                .header("x-vox-widget", widget)
                .json(&entry)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    entry["source"] = json!("android_widget");
    entry["occurred_at"] = json!("2025-03-01T23:56:00Z");
    entry["operation_id"] = json!(Uuid::new_v4());
    assert_eq!(
        client
            .post(&finish)
            .bearer_auth("fixture")
            .json(&entry)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let view = list()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(view["actions"].as_array().unwrap().len(), 1);
    assert_eq!(view["actions"][0]["last_at"], "2025-03-02T23:56:00Z");
    assert!(view["actions"][0].get("value").is_none());
    assert!(view["actions"][0].get("why").is_none());
    assert_eq!(
        client
            .post(&finish)
            .header("x-vox-widget", widget)
            .json(&entry)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let choice = Uuid::new_v4();
    let change = |body: serde_json::Value| {
        client
            .post(&actions)
            .bearer_auth("fixture")
            .json(&body)
            .send()
    };
    let duplicate =
        json!({"add":{"id":choice,"name":"Book","mode":"pick","icon":"book","options":["A","A"]}});
    assert_eq!(
        change(duplicate).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let options =
        json!({"add":{"id":choice,"name":"Book","mode":"pick","icon":"book","options":["A","B"]}});
    assert_eq!(change(options).await.unwrap().status(), StatusCode::OK);
    entry["action_id"] = json!(choice);
    entry["operation_id"] = json!(Uuid::new_v4());
    entry["value"] = json!(2);
    let post = |v: &serde_json::Value| client.post(&finish).bearer_auth("fixture").json(v).send();
    assert_eq!(
        post(&entry).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    entry["value"] = json!(1);
    assert_eq!(post(&entry).await.unwrap().status(), StatusCode::OK);
    let remaining = change(json!({"hide":choice}))
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(remaining["actions"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["actions"][0]["why"], "Quiet time");
    let mut body = json!({"operation_id":Uuid::new_v4(),"occurred_at":"2027-01-01T23:56:00.000Z","time_zone":"Asia/Kolkata","source":"android_widget","kind":"pushups","amount":10,"unit":"rep"});
    assert_eq!(
        client.post(&url).json(&body).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let send =
        |entry: &serde_json::Value| client.post(&url).bearer_auth("fixture").json(entry).send();
    for _ in 0..2 {
        let result = send(&body).await.unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(
            result.json::<serde_json::Value>().await.unwrap(),
            json!({"ok":true})
        );
    }
    body["amount"] = json!(11);
    assert_eq!(send(&body).await.unwrap().status(), StatusCode::CONFLICT);
    body["amount"] = json!(0);
    assert_eq!(send(&body).await.unwrap().status(), StatusCode::BAD_REQUEST);
    let mac = json!({"operation_id":Uuid::new_v4(),"occurred_at":"2027-01-01T23:56:00.000Z","time_zone":"Asia/Calcutta","source":"mac_widget","kind":"reading.finished","book":"Dune"});
    assert_eq!(send(&mac).await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        client
            .get(url)
            .bearer_auth("fixture")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}
