use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use std::sync::{Arc, Mutex};
use vox_connections::{
    SourceOrder, Storage, Upsert,
    providers::{Account, LinkedAccount, Tokens, devrev, github, google},
};

#[tokio::test]
async fn calendar_retry_and_conditional_move() {
    let stored = Arc::new(Mutex::new(Value::Null));
    let create = stored.clone();
    let read = stored.clone();
    let edit = stored.clone();
    let api = Router::new()
        .route(
            "/events",
            post(
                move |h: HeaderMap, Json(mut data): Json<Value>| async move {
                    assert_eq!(h["authorization"], "Bearer fixture");
                    let mut saved = create.lock().unwrap();
                    if !saved.is_null() {
                        return Err(StatusCode::CONFLICT);
                    }
                    data["status"] = json!("confirmed");
                    data["organizer"] = json!({"self":true});
                    data["etag"] = json!("revision1");
                    *saved = data.clone();
                    Ok(Json(data))
                },
            ),
        )
        .route(
            "/events/{id}",
            get(move || async move { Json(read.lock().unwrap().clone()) }).patch(
                move |h: HeaderMap, Json(data): Json<Value>| async move {
                    assert_eq!(h["if-match"], "revision1");
                    assert_eq!(data.as_object().unwrap().len(), 2);
                    let mut saved = edit.lock().unwrap();
                    saved["start"] = data["start"].clone();
                    saved["end"] = data["end"].clone();
                    saved["etag"] = json!("revision2");
                    Json(saved.clone())
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/events", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let instance = Uuid::new_v4();
    let request_id = Uuid::new_v4();
    let record = Uuid::new_v4();
    let id = request_id.simple().to_string();
    let start = Utc::now();
    let client = reqwest::Client::new();
    let run = |cmd| apply_event(&client, &base, "fixture", cmd, Some(id.as_str()));
    let create = |minutes| CalendarCommand::Create {
        instance,
        request_id,
        title: "Planning".into(),
        start,
        minutes,
    };
    assert!(run(create(0)).await.is_err());
    let saved = run(create(30)).await.unwrap();
    assert_eq!(saved, run(create(30)).await.unwrap());
    assert!(run(create(50)).await.is_err());
    let inspect = || CalendarCommand::Inspect { instance, record };
    assert_eq!(saved, run(inspect()).await.unwrap());
    let change = || CalendarCommand::Move {
        instance,
        record,
        etag: "revision1".into(),
        start: start + TimeDelta::hours(1),
        minutes: 20,
    };
    assert_eq!(run(change()).await.unwrap()["etag"], "revision2");
    assert!(run(change()).await.is_err());
    for unsafe_fields in [
        json!({"organizer":{"self":false}}),
        json!({"recurrence":[]}),
        json!({"attendees":[{}]}),
        json!({"locked":true}),
        json!({"status":"cancelled"}),
        json!({"start":{"date":"2027-02-01"}}),
    ] {
        let mut item = stored.lock().unwrap().clone();
        item.as_object_mut()
            .unwrap()
            .extend(unsafe_fields.as_object().unwrap().clone());
        assert!(single(&item).is_err());
    }
    server.abort();
}

#[tokio::test]
#[ignore = "isolated PostgreSQL"]
async fn reviewed_memory_checks_owner_and_revocation() {
    use crate::connections::memory::Mutation;
    let mut host = crate::StorageHost::connect(
        &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    host.enable_database_blueprints().await.unwrap();
    let api = ConnectionService::new(host, &[0; 32], None, None)
        .unwrap()
        .enable_memory()
        .await
        .unwrap()
        .with_memory_chat();
    let owner = Uuid::new_v4();
    let memory = api.memory(owner).unwrap();
    let settings = |generation, enabled| {
        Mutation::Settings(serde_json::from_value(json!({
        "operation_id":Uuid::new_v4(),"expected_generation":generation,"change":{"enabled":enabled}
    })).unwrap())
    };
    let subject = "Launch";
    memory.apply(Mutation::Add(serde_json::from_value(json!({
        "operation_id":Uuid::new_v4(),"expected_generation":0,
        "change":{"item":{"content":{"kind":"note","subject":subject,"value":"Ship Friday"},"expires_at":null}}
    })).unwrap())).await.unwrap();
    assert!(api.blueprint_memory(owner, subject).await.is_err());
    memory.apply(settings(1, true)).await.unwrap();
    let visible = api.blueprint_memory(owner, subject).await.unwrap();
    assert_eq!(visible["facts"][0]["statement"], "Ship Friday");
    assert_eq!(
        api.blueprint_memory(owner, "unrelated").await.unwrap()["facts"],
        json!([])
    );
    assert!(api.blueprint_memory(Uuid::new_v4(), subject).await.is_err());
    memory.apply(settings(2, false)).await.unwrap();
    assert!(api.blueprint_memory(owner, subject).await.is_err());
}

#[tokio::test]
#[ignore = "isolated PostgreSQL"]
async fn scoped_provider_records_and_calendar_opt_in() {
    let mut host = crate::StorageHost::connect(
        &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    host.enable_database_blueprints().await.unwrap();
    let mut api = ConnectionService::new(host, &[0; 32], None, None)
        .unwrap()
        .with_more_providers(
            Some((
                google::Client::new("test", "fixture").unwrap(),
                "https://example.com/callback".parse().unwrap(),
            )),
            false,
            Some(devrev::Client::new().unwrap()),
        );
    api.github = Some(github::Client::new().unwrap());
    let service = Arc::new(api);
    let t = Uuid::new_v4();
    let other = Uuid::new_v4();
    let account = |id: &str| LinkedAccount {
        account: Account {
            id: id.to_owned(),
            display_name: Some("Example".into()),
        },
        tokens: Tokens {
            access_token: "fixture".into(),
            refresh_token: "fixture".into(),
            expires_in: 3600,
            refresh_expires_in: None,
        },
    };
    // Match connector storage precision even on hosts with nanosecond clocks.
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    for (p, row) in [
        (
            Provider::DevRev,
            json!({"work_id":"private","display_id":"ISS-1","title":"Issue","description":"private","kind":"issue","work_created_at":now,"modified_at":now}),
        ),
        (
            Provider::Github,
            json!({"title":"Commit","occurred_at":now,"kind":"commit","repository":"owner/repo","url":"https://github.com/private","additions":"12","deletions":"2"}),
        ),
        (
            Provider::GoogleCalendar,
            json!({"event_id":"private","title":"Call","status":"confirmed","all_day":false,"start_at":now,"end_at":now+TimeDelta::hours(1)}),
        ),
    ] {
        let instance = service
            .save_account(t, p, account("account"), None)
            .await
            .unwrap()
            .instance_id;
        let scope = service.connector_scope(t, p, instance).await.unwrap();
        let resource = p.spec().manifest().resources.remove(0);
        scope
            .upsert(
                &resource.name,
                Upsert {
                    schema_version: resource.version,
                    provider_key: "fixture".into(),
                    order: SourceOrder::Revision(1),
                    data: serde_json::from_value(row.clone()).unwrap(),
                },
            )
            .await
            .unwrap();
        let rows = service.blueprint_records(t, p, instance).await.unwrap();
        assert_eq!(rows.len(), 1);
        if p == Provider::Github {
            assert_eq!(rows[0]["note"], "owner/repo · +12 / −2");
        }
        assert_eq!(rows[0]["label"], row["title"]);
        assert!(!json!(rows).to_string().contains("private"));
        assert!(service.blueprint_records(other, p, instance).await.is_err());
        if p != Provider::GoogleCalendar {
            continue;
        }
        let access = || service.blueprint_calendar(t, CalendarCommand::Access { instance });
        assert_eq!(access().await.unwrap()["enabled"], false);
        let link = service.begin_oauth_link(t, p).await.unwrap();
        assert!(!link.url.contains("calendar.events.owned"));
        let link = service
            .blueprint_calendar(t, CalendarCommand::Authorize { instance })
            .await
            .unwrap();
        assert!(
            link["url"]
                .as_str()
                .unwrap()
                .contains("calendar.events.owned")
        );
        let url = url::Url::parse(link["url"].as_str().unwrap()).unwrap();
        let state = url.query_pairs().find(|(k, _)| k == "state").unwrap().1;
        let declined = service
            .oauth_callback(true, &state, Some("fixture"), Some("openid email"))
            .await;
        assert!(matches!(
            declined,
            Err(ConnectionError::Provider(ProviderError::Authorization))
        ));
        assert_eq!(access().await.unwrap()["enabled"], false);
        assert!(
            service
                .save_authorized_account(t, p, account("wrong"), None, Some(instance))
                .await
                .is_err()
        );
        service
            .save_authorized_account(t, p, account("account"), None, Some(instance))
            .await
            .unwrap();
        assert_eq!(access().await.unwrap()["enabled"], true);
        service
            .blueprint_calendar(t, CalendarCommand::Disable { instance })
            .await
            .unwrap();
        assert_eq!(access().await.unwrap()["enabled"], false);
        assert!(
            service
                .blueprint_calendar(
                    t,
                    CalendarCommand::Create {
                        instance,
                        request_id: Uuid::new_v4(),
                        title: "Denied".into(),
                        start: now,
                        minutes: 60
                    }
                )
                .await
                .is_err()
        );
    }
}
