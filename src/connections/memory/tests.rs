use super::*;
use crate::{activity::Activity, column, provisioning::registered};
use serde_json::{Value, json};

fn add(generation: i64, value: &str) -> Mutation {
    Mutation::Add(Write {
        operation_id: Uuid::new_v4(),
        expected_generation: generation,
        change: Create {
            origin: None,
            item: Draft {
                content: Content::Note {
                    subject: "test".into(),
                    value: value.into(),
                    aliases: vec![],
                },
                expires_at: None,
            },
        },
    })
}
fn reset(generation: i64, count: usize, id: Uuid) -> Mutation {
    Mutation::Reset(Write {
        operation_id: id,
        expected_generation: generation,
        change: Clear {
            confirm: true,
            expected_count: count,
        },
    })
}

#[test]
fn memory_catalog_never_grants_agent_access() {
    let spec = spec();
    spec.validate().unwrap();
    assert!(
        spec.functions
            .iter()
            .all(|f| f.descriptor.model_access == ModelAccess::None)
    );
    assert!(spec.exports.is_empty() && spec.inputs.is_empty());
    assert_eq!(spec.slots.len(), 1);
    assert_eq!(spec.slots[0].id, "memory_manager");
    assert_eq!(spec.slots[0].capacity, 1);
    for enabled in [true, false] {
        let (modules, edges) =
            crate::module_catalog(json!({"memory":enabled}), true, Uuid::new_v4());
        assert_eq!(modules.iter().any(|m| m["id"] == MODULE), enabled);
        assert!(
            !serde_json::to_string(&edges)
                .unwrap()
                .contains("\"memory\"")
        );
    }
}

#[test]
fn memory_validation_and_duplicate_matching() {
    let note = |value: &str| Content::Note {
        subject: "Atlas".into(),
        value: value.into(),
        aliases: vec![],
    };
    assert!(note("Alpha  BETA").duplicate(&note("alpha beta")));
    assert!(!note("alpha").duplicate(&note("beta")));
    for bad in [
        "",
        " space",
        "two\nlines",
        "my api key is private",
        "OTP 123456",
        &"y".repeat(321),
    ] {
        assert!(!note(bad).valid());
    }
    let pref = |s: &str| Content::Preference {
        key: Preference::AnswerLength,
        value: s.into(),
        apply_automatically: false,
    };
    assert!(pref("concise").duplicate(&pref("detailed")));
    assert!(!pref("force a tool").valid());
    assert!(
        serde_json::from_value::<Content>(
            json!({"kind":"note","subject":"x","value":"y","apply_automatically":true})
        )
        .is_err()
    );
}

async fn fixture() -> ConnectionService {
    let host = StorageHost::connect(
        &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    ConnectionService::new(host, &[4; 32], None, None)
        .unwrap()
        .enable_memory()
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated Postgres"]
async fn memory_scrubs_and_fences_storage() {
    let service = fixture().await;
    let owner = Uuid::new_v4();
    let memory = service.memory(owner).unwrap();
    let host = &service.storage;
    let db = &host.admin;
    let mut expired = add(0, "expired");
    if let Mutation::Add(w) = &mut expired {
        w.change.item.expires_at = Some(Utc::now() - chrono::Duration::days(1))
    }
    assert!(memory.apply(expired).await.is_err());
    assert!(binding(host, owner, false).await.unwrap().is_none());
    let first = memory.apply(add(0, "test marker")).await.unwrap();
    let id = first.id.unwrap();
    let scope = binding(host, owner, false).await.unwrap().unwrap();
    let resource = registered(db, MODULE, ITEMS).await.unwrap().unwrap();
    let read = || {
        db.query_one(stmt(
            format!("SELECT * FROM vox_storage.{} WHERE id=$1", resource.table()),
            [id.into()],
        ))
    };
    let raw = read().await.unwrap().unwrap();
    let sealed: String = column(&raw, "f_sealed").unwrap();
    assert!(!sealed.is_empty() && !sealed.contains("test marker"));
    assert!(
        service
            .cipher
            .open::<Value>(
                &memory.context(Uuid::new_v4()),
                STANDARD.decode(&sealed).unwrap()
            )
            .is_err()
    );
    let del = || {
        Mutation::Forget(
            id,
            Write {
                operation_id: Uuid::new_v4(),
                expected_generation: 1,
                change: Delete {
                    expected_revision: 1,
                },
            },
        )
    };
    let set_delete = |allowed: bool| {
        db.execute(stmt("UPDATE vox_storage.bindings SET grants=jsonb_set(grants,'{1,delete}',to_jsonb($2::boolean)) WHERE instance_id=$1",[scope.instance.into(),allowed.into()]))
    };
    set_delete(false).await.unwrap();
    assert!(matches!(
        memory.apply(del()).await,
        Err(WriteError::Storage(StorageError::Denied))
    ));
    assert_eq!(memory.access().await.unwrap().generation, 1);
    let mut desc = serde_json::to_value(spec()).unwrap();
    desc["capabilities"] = desc["functions"].clone();
    project_catalog(
        &mut desc,
        &service.storage_edges(owner).await.unwrap(),
        true,
    );
    assert!(
        desc["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| !f["id"].as_str().unwrap().starts_with("forget"))
    );
    set_delete(true).await.unwrap();
    memory.apply(del()).await.unwrap();
    let raw = read().await.unwrap().unwrap();
    assert_eq!(column::<String>(&raw, "f_sealed").unwrap(), "");
    assert!(
        column::<Option<DateTime<Utc>>>(&raw, "deleted_at")
            .unwrap()
            .is_some()
    );
    host.revoke(owner, scope.instance).await.unwrap();
    assert!(!service.memory_available(owner, false).await.unwrap());
    assert!(matches!(
        memory.apply(add(0, "cannot rebind")).await,
        Err(WriteError::Storage(StorageError::Denied))
    ));
    assert!(matches!(
        scope.read_bound(ITEMS, id).await,
        Err(StorageError::Denied)
    ));
}

#[tokio::test]
#[ignore = "requires isolated Postgres"]
async fn memory_reset_receipts_and_cleanup_projection() {
    let mut service = fixture().await;
    let owner = Uuid::new_v4();
    let memory = service.memory(owner).unwrap();
    memory.apply(add(0, "one")).await.unwrap();
    memory.apply(add(1, "two")).await.unwrap();
    let mut events = service.subscribe_activity();
    let op = Uuid::new_v4();
    memory.apply(reset(2, 2, op)).await.unwrap();
    assert!(memory.apply(reset(2, 2, op)).await.unwrap().replayed);
    memory.apply(reset(3, 0, Uuid::new_v4())).await.unwrap();
    let mut deletes = vec![];
    while let Ok(event) = events.try_recv() {
        if let Activity::CanvasActivity {
            operation: "storage.delete",
            count,
            ..
        } = event.activity
        {
            deletes.push(count)
        }
    }
    assert_eq!(deletes, [2]);
    let db = &service.storage.admin;
    let r=db.query_one(stmt("SELECT r.name FROM vox_storage.receipts c JOIN vox_storage.resources r ON r.id=c.resource_id WHERE tenant_id=$1 AND operation_id=$2",[owner.into(),op.into()])).await.unwrap().unwrap();
    assert_eq!(column::<String>(&r, "name").unwrap(), CONTROLS);
    let t = registered(db, MODULE, ITEMS)
        .await
        .unwrap()
        .unwrap()
        .table();
    let r=db.query_one(stmt(format!("SELECT count(*) AS erased FROM vox_storage.{t} WHERE tenant_id=$1 AND deleted_at IS NOT NULL AND f_sealed=''"),[owner.into()])).await.unwrap().unwrap();
    assert_eq!(column::<i64>(&r, "erased").unwrap(), 2);
    service.memory_enabled = false;
    let storage = service.storage_edges(owner).await.unwrap();
    assert!(
        !storage
            .iter()
            .any(|e| e.storage_allows(MODULE, ITEMS, Operation::Write))
    );
    let (modules, _) = crate::module_catalog(json!({"memory":true}), true, Uuid::new_v4());
    let mut desc = modules.into_iter().find(|m| m["id"] == MODULE).unwrap();
    project_catalog(&mut desc, &storage, false);
    assert!(desc["instance_id"].is_string());
    let ids: Vec<_> = desc["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "get_memory_access",
            "list_memories",
            "get_memory",
            "forget_memory",
            "forget_all_memories"
        ]
    );
}

#[tokio::test]
#[ignore = "requires isolated Postgres"]
async fn memory_pilot_keeps_owner_access_and_fences_ratings() {
    let owner = Uuid::new_v4();
    let stranger = Uuid::new_v4();
    let pilot = fixture()
        .await
        .with_memory_chat()
        .with_memory_voice()
        .with_memory_pilot(&owner.to_string())
        .unwrap();
    let paused = fixture()
        .await
        .with_memory_chat()
        .with_memory_voice()
        .with_memory_pilot("")
        .unwrap();
    assert!(fixture().await.with_memory_pilot("not-an-account").is_err());
    let mem = pilot.memory(owner).unwrap();
    let settings = |n, enabled| {
        Mutation::Settings(Write {
            operation_id: Uuid::new_v4(),
            expected_generation: n,
            change: Settings { enabled },
        })
    };
    mem.apply(add(0, "PRIVATE_MARKER")).await.unwrap();
    assert!(mem.chat_grant().await.unwrap().is_none());
    mem.apply(settings(1, true)).await.unwrap();
    let grant = mem.chat_grant().await.unwrap().unwrap();
    let other = paused.memory(owner).unwrap();
    let policy = other.access().await.unwrap();
    assert!(
        policy.enabled && !policy.chat_available && !policy.voice_available && !policy.agent_access
    );
    assert!(other.chat_grant().await.unwrap().is_none());
    assert!(
        other
            .snapshot(grant, chat::Projection::Recall)
            .await
            .is_err()
    );
    let mut module = serde_json::to_value(spec()).unwrap();
    module["capabilities"] = module["functions"].clone();
    project_catalog(
        &mut module,
        &pilot.storage_edges(owner).await.unwrap(),
        true,
    );
    assert!(other.chat_catalog(&mut module).await.is_none());
    assert!(!module["capabilities"].to_string().contains("rate_memory"));
    assert!(mem.chat_catalog(&mut module).await.is_some());
    assert!(module["capabilities"].to_string().contains("rate_memory"));
    let snapshot = mem.snapshot(grant, chat::Projection::Recall).await.unwrap();
    let mut ctx = snapshot.context("test", Some("test"));
    ctx.newest = Some(Utc::now() - chrono::TimeDelta::days(1));
    let issue = |context: &chat::ContextData| {
        let mut fields = json!({});
        mem.offer_feedback(grant, context, false, &mut fields);
        assert!(!fields.to_string().contains("PRIVATE_MARKER"));
        fields["memory_feedback"].clone()
    };
    let token = issue(&ctx);
    let rate = |token: &Value, rating: &str| {
        serde_json::from_value(json!({"rating":rating,"session_ms":100,"token":token})).unwrap()
    };
    assert!(
        serde_json::from_value::<Feedback>(
            json!({"rating":"wrong","session_ms":100,"token":token,"question":"forbidden"})
        )
        .is_err()
    );
    assert!(
        pilot
            .memory(stranger)
            .unwrap()
            .rate(rate(&token, "wrong"))
            .await
            .is_err()
    );
    assert!(other.rate(rate(&token, "helpful")).await.is_err());
    assert!(mem.rate(rate(&token, "missed")).await.is_err());
    mem.rate(rate(&token, "helpful")).await.unwrap();
    mem.rate(rate(&token, "helpful")).await.unwrap();
    let replica = fixture()
        .await
        .with_memory_chat()
        .with_memory_pilot(&owner.to_string())
        .unwrap();
    let second = replica.memory(owner).unwrap();
    second.rate(rate(&token, "helpful")).await.unwrap();
    assert!(second.rate(rate(&token, "wrong")).await.is_err());
    assert!(replica.memory_pilot.as_ref().unwrap().drain().is_none());
    let miss = issue(&snapshot.context("unknown", Some("unknown")));
    assert!(mem.rate(rate(&miss, "helpful")).await.is_err());
    mem.rate(rate(&miss, "missed")).await.unwrap();
    let counts = pilot.memory_pilot.as_ref().unwrap().drain().unwrap();
    assert_eq!(
        json!(counts),
        json!({"helpful":1,"helpful_prior_session":1,"missed":1})
    );
    ctx.expires = Some(Utc::now() - chrono::TimeDelta::minutes(1));
    assert!(mem.rate(rate(&issue(&ctx), "wrong")).await.is_err());
    other.apply(reset(2, 1, Uuid::new_v4())).await.unwrap();
    assert!(mem.rate(rate(&token, "helpful")).await.is_err());
    assert_eq!(mem.access().await.unwrap().generation, 3);
}
