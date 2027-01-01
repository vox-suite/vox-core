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
