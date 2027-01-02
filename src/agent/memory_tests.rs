use super::*;
use crate::connections::memory::{Create, Mutation, Settings, Write};
fn plain(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"content":text}}]})
}
fn write<T: serde::de::DeserializeOwned>(generation: i64, change: Value) -> Write<T> {
    serde_json::from_value(
        json!({"operation_id":Uuid::new_v4(),"expected_generation":generation,"change":change}),
    )
    .unwrap()
}
#[tokio::test]
#[ignore = "isolated PostgreSQL"]
async fn memory_provider_projection_and_receipts() {
    let host = crate::StorageHost::connect(
        &env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    let owner = Uuid::new_v4();
    let service = Arc::new(
        ConnectionService::new(host, &[9; 32], None, None)
            .unwrap()
            .enable_memory()
            .await
            .unwrap()
            .with_memory_chat()
            .with_memory_pilot(&owner.to_string())
            .unwrap(),
    );
    let store = service.memory(owner).unwrap();
    let add = |n, c| Mutation::Add(write::<Create>(n, json!({"item":{"content":c}})));
    store
        .apply(add(
            0,
            json!({"kind":"note","subject":"Atlas","value":"PRIVATE_MARKER","aliases":["Alpine"]}),
        ))
        .await
        .unwrap();
    store.apply(add(1,json!({"kind":"preference","key":"answer_length","value":"concise","apply_automatically":true}))).await.unwrap();
    let mut off = ConnectorTurn::new(&service, owner, None).await.unwrap();
    off.enable_chat_memory().await;
    assert!(off.memory.grant.is_none());
    let setting = |n, on| Mutation::Settings(write::<Settings>(n, json!({"enabled":on})));
    store.apply(setting(2, true)).await.unwrap();
    assert!(store.access().await.unwrap().agent_access);
    let mut other = ConnectorTurn::new(&service, Uuid::new_v4(), None)
        .await
        .unwrap();
    other.enable_chat_memory().await;
    let skipped = ConnectorTurn::new(&service, owner, None).await.unwrap();
    let turn = || async {
        let mut turn = ConnectorTurn::new(&service, owner, None).await.unwrap();
        turn.enable_chat_memory().await;
        turn
    };
    let general = turn().await;
    let recall = turn().await;
    let suggestion = turn().await;
    let changed = turn().await;
    let stop = plain("ordinary");
    let (agent,model,server)=mock_model([
        stop.clone(),stop.clone(),stop.clone(),
        stop.clone(),plain(r#"{"answer":"short","citations":[]}"#),
        tool_request("recall_memory",r#"{"query":"Alpine"}"#),plain(r#"{"answer":"onboarding","citations":[1]}"#),
        tool_request("propose_memory",r#"{"action":"save","entries":[{"kind":"note","subject":"Mars","value":"launch","evidence":"Mars means launch"}]}"#),
        stop.clone(),
    ]).await;
    let rule = Rule::agent_dispatch();
    for t in [&off, &skipped, &other] {
        agent.chat("Atlas?", &rule, Some(t), |_| {}).await.unwrap();
    }
    assert_eq!(
        agent
            .chat("Explain an index", &rule, Some(&general), |_| {})
            .await
            .unwrap(),
        "short"
    );
    assert_eq!(
        agent
            .chat("What is Alpine?", &rule, Some(&recall), |_| {})
            .await
            .unwrap(),
        "onboarding"
    );
    let mut result = json!({});
    recall.attach_memory_result(&mut result);
    assert_eq!(result["memory_references"].as_array().unwrap().len(), 1);
    assert!(result["memory_references"][0]["id"].is_string());
    assert!(!result.to_string().contains("PRIVATE_MARKER"));
    assert!(result["memory_feedback"].is_string());
    store
        .rate(
            serde_json::from_value(
                json!({"token":result["memory_feedback"],"rating":"helpful","session_ms":100}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    agent
        .chat(
            "Remember Mars means launch",
            &rule,
            Some(&suggestion),
            |_| {},
        )
        .await
        .unwrap();
    let mut preview = json!({});
    suggestion.attach_memory_result(&mut preview);
    assert_eq!(preview["memory_proposal"]["generation"], 3);
    assert_eq!(
        preview["memory_proposal"]["choices"][0]["content"]["subject"],
        "Mars"
    );
    assert_eq!(store.access().await.unwrap().generation, 3);
    let missed = turn().await;
    model
        .lock()
        .unwrap()
        .replies
        .push_front(tool_request("recall_memory", r#"{"query":"Missing"}"#));
    agent
        .chat("What is Missing?", &rule, Some(&missed), |_| {})
        .await
        .unwrap();
    let mut fields = json!({});
    missed.attach_memory_result(&mut fields);
    assert!(fields.get("memory_references").is_none());
    store
        .rate(
            serde_json::from_value(
                json!({"token":fields["memory_feedback"],"rating":"missed","session_ms":200}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(store.access().await.unwrap().generation, 3);
    store.apply(setting(3, false)).await.unwrap();
    agent
        .chat("Atlas?", &rule, Some(&changed), |_| {})
        .await
        .unwrap();
    let reqs = &model.lock().unwrap().requests;
    assert_eq!(reqs.len(), 10);
    for (i, r) in reqs.iter().enumerate() {
        assert_eq!(r.to_string().contains("PRIVATE_MARKER"), i == 6);
        assert!(
            !r.to_string().contains("memory_feedback") && !r.to_string().contains("rate_memory")
        );
        if i < 3 {
            assert!(!r.to_string().contains("recall_memory"))
        }
        if [4, 6].contains(&i) {
            assert!(r.get("tools").is_none())
        }
    }
    assert!(reqs[3].to_string().contains("propose_memory"));
    assert!(reqs[4]["messages"].to_string().contains("concise"));
    server.abort();
}

#[tokio::test]
#[ignore = "isolated PostgreSQL"]
async fn memory_changed_during_completion_is_discarded() {
    let host = crate::StorageHost::connect(
        &env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    let service = Arc::new(
        ConnectionService::new(host, &[8; 32], None, None)
            .unwrap()
            .enable_memory()
            .await
            .unwrap()
            .with_memory_chat(),
    );
    let owner = Uuid::new_v4();
    let store = service.memory(owner).unwrap();
    store
        .apply(Mutation::Add(write::<Create>(
            0,
            json!({"item":{"content":{"kind":"note","subject":"Atlas","value":"SYNTHETIC"}}}),
        )))
        .await
        .unwrap();
    let setting = |n, on| Mutation::Settings(write::<Settings>(n, json!({"enabled":on})));
    store.apply(setting(1, true)).await.unwrap();
    let mut turn = ConnectorTurn::new(&service, owner, None).await.unwrap();
    turn.enable_chat_memory().await;
    let model_service = service.clone();
    let app = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| async move {
            if req.get("tools").is_some() {
                assert!(!req.to_string().contains("SYNTHETIC"));
                Json(tool_request("recall_memory", r#"{"query":"Atlas"}"#))
            } else {
                assert!(req.to_string().contains("SYNTHETIC"));
                model_service
                    .memory(owner)
                    .unwrap()
                    .apply(setting(2, false))
                    .await
                    .unwrap();
                Json(plain(r#"{"answer":"SYNTHETIC","citations":[1]}"#))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent = Agent::new(
        "test".into(),
        "test".into(),
        format!("http://{}/", listener.local_addr().unwrap()),
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let result = agent
        .chat(
            "What is Atlas?",
            &Rule::agent_dispatch(),
            Some(&turn),
            |_| {},
        )
        .await
        .unwrap();
    assert!(!result.contains("SYNTHETIC"));
    let mut fields = json!({});
    turn.attach_memory_result(&mut fields);
    assert_eq!(fields, json!({"memory_status":"unavailable"}));
    assert!(!store.access().await.unwrap().agent_access);
    server.abort();
}

#[tokio::test]
#[ignore = "isolated PostgreSQL with desktop voice migrations"]
async fn memory_voice_checks_active_owner_and_replica_revocation() {
    use sea_orm::ConnectionTrait;
    let connect = async || {
        let host = crate::StorageHost::connect(
            &env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        let db = host.admin.clone();
        let service = ConnectionService::new(host, &[9; 32], None, None)
            .unwrap()
            .enable_memory()
            .await
            .unwrap()
            .with_memory_chat()
            .with_memory_voice();
        (service, db)
    };
    let (service, db) = connect().await;
    let (other, _) = connect().await;
    let owner = Uuid::new_v4();
    let session = Uuid::new_v4();
    db.execute(crate::stmt(
        "INSERT INTO auth.users (id) VALUES ($1)",
        [owner.into()],
    ))
    .await
    .unwrap();
    db.execute(crate::stmt("INSERT INTO public.voice_sessions (id,channel,status,started_at) VALUES ($1,'desktop','active',now())",[session.into()])).await.unwrap();
    db.execute(crate::stmt(
        "INSERT INTO vox_connectors.desktop_voice_owners (session_id,tenant_id) VALUES ($1,$2)",
        [session.into(), owner.into()],
    ))
    .await
    .unwrap();
    let store = service.memory(owner).unwrap();
    store
        .apply(Mutation::Add(write::<Create>(
            0,
            json!({"item":{"content":{"kind":"note","subject":"Atlas","value":"PRIVATE_MARKER"}}}),
        )))
        .await
        .unwrap();
    let setting = |generation, enabled| {
        Mutation::Settings(write::<Settings>(generation, json!({"enabled":enabled})))
    };
    store.apply(setting(1, true)).await.unwrap();
    let grant = store.chat_grant().await.unwrap().unwrap();
    let (agent,model,server)=mock_model([
        tool_request("recall_memory",r#"{"query":"Atlas"}"#),
        tool_request("propose_memory",r#"{"action":"save","entries":[{"kind":"note","subject":"Mars","value":"launch","evidence":"Mars means launch"}]}"#),
    ]).await;
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let identity = AgentIdentity::default();
    let speak = async |id, turn, text: &str| {
        agent
            .voice_stream(
                &identity,
                &[],
                text,
                Some((&service, id)),
                false,
                None,
                Some(VoiceStream {
                    memory_turn: Some(turn),
                    session: Some(session),
                    preview: None,
                    tx: &tx,
                    confirmation: None,
                }),
            )
            .await
    };
    let paused = connect().await.0.with_memory_pilot("").unwrap();
    let denied = agent
        .voice_stream(
            &identity,
            &[],
            "What is Atlas?",
            Some((&paused, owner)),
            false,
            None,
            Some(VoiceStream {
                memory_turn: Some(0),
                session: Some(session),
                preview: None,
                tx: &tx,
                confirmation: None,
            }),
        )
        .await
        .unwrap();
    assert_eq!(denied["memory_disabled"], true);
    assert!(denied.get("memory").is_none());
    assert!(speak(Uuid::new_v4(), 0, "What is Atlas?").await.is_err());
    let result = speak(owner, 1, "What is Atlas?").await.unwrap();
    assert_eq!(result["memory"]["turn"], 1);
    assert_eq!(result["memory"]["session_id"], json!(session));
    assert_eq!(result["memory"]["generation"], 2);
    assert!(result["memory"]["memory_references"][0]["id"].is_string());
    assert!(!result.to_string().contains("PRIVATE_MARKER"));
    assert!(result["memory"].get("memory_feedback").is_none());
    let proposed = speak(owner, 2, "Remember Mars means launch").await.unwrap();
    assert_eq!(proposed["memory"]["memory_proposal"]["action"], "save");
    assert_eq!(store.access().await.unwrap().generation, 2);
    // Matched local Core calls only. No STT endpointing, preview savings or
    // synthesis here, so these are not end-to-end first-audio measurements.
    let mut samples = [vec![], vec![], vec![]];
    for i in 0..20 {
        for (mode, times) in samples.iter_mut().enumerate() {
            let (prompt, reply) = if mode == 2 {
                (
                    "What is Atlas?",
                    tool_request("recall_memory", r#"{"query":"Atlas"}"#),
                )
            } else {
                ("What is gravity?", plain("Gravity is attraction."))
            };
            model.lock().unwrap().replies.push_back(reply);
            let start = std::time::Instant::now();
            let result = agent
                .voice_stream(
                    &identity,
                    &[],
                    prompt,
                    Some((&service, owner)),
                    false,
                    None,
                    Some(VoiceStream {
                        memory_turn: (mode > 0).then_some(i + 3),
                        session: (mode > 0).then_some(session),
                        preview: None,
                        tx: &tx,
                        confirmation: None,
                    }),
                )
                .await
                .unwrap();
            times.push(start.elapsed());
            assert_eq!(result.get("memory").is_some(), mode == 2);
            assert_eq!(
                model.lock().unwrap().requests.last().unwrap()["tools"]
                    .to_string()
                    .contains("recall_memory"),
                mode > 0
            );
        }
    }
    for (mode, times) in ["off", "on", "explicit recall"]
        .iter()
        .zip(samples.iter_mut())
    {
        times.sort();
        eprintln!(
            "voice memory {mode} fixture p50 {:?} p95 {:?}",
            times[9], times[18]
        );
    }
    other
        .memory(owner)
        .unwrap()
        .apply(setting(2, false))
        .await
        .unwrap();
    assert!(
        store
            .snapshot(grant, crate::connections::memory::chat::Projection::Recall)
            .await
            .is_err()
    );
    assert_eq!(
        speak(owner, 23, "yes").await.unwrap()["memory_disabled"],
        true
    );
    db.execute(crate::stmt(
        "UPDATE public.voice_sessions SET ended_at=now() WHERE id=$1",
        [session.into()],
    ))
    .await
    .unwrap();
    assert!(speak(owner, 24, "What is Atlas?").await.is_err());
    let requests = &model.lock().unwrap().requests;
    assert_eq!(requests.len(), 62);
    assert!(
        requests
            .iter()
            .all(|req| !req.to_string().contains("PRIVATE_MARKER"))
    );
    server.abort();
}
