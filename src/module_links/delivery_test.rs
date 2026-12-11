use super::*;
use crate::{
    Grant, StorageHost,
    timeline::{Query, Timeline},
};
use serde_json::{Value, json};
use vox_connections::{SourceOrder, Storage, Upsert, providers::google};

#[tokio::test]
async fn delivery_rejects_an_unregistered_export_before_reading_storage() {
    let entries = &modules::spec(crate::timeline::MODULE).unwrap().exports[0];
    for module in ["spotify", "google_calendar"] {
        let result: Result<(Option<ActivityChange>, ())> = read_export(module, entries, || async {
            panic!("unexpected storage read for an undeclared export");
        })
        .await;
        assert!(result.is_err());
    }
}

async fn store_calendar_event(
    scope: &ScopedStorage,
    revision: i64,
    status: &str,
    start: Option<&str>,
) -> Uuid {
    let fields = json!({
        "event_id": "calendar-event", "title": "Meeting", "all_day": false,
        "status": status, "start_at": start
    });
    scope
        .upsert(
            "events",
            Upsert {
                schema_version: 1,
                provider_key: "calendar-event".into(),
                order: SourceOrder::Revision(revision),
                data: fields.as_object().unwrap().clone(),
            },
        )
        .await
        .unwrap()
        .receipt
        .source
        .record_id
}

async fn events(timeline: &Timeline<'_>, tenant: Uuid, link: Uuid) -> Vec<Value> {
    timeline
        .query(tenant, Query::default(), &[link])
        .await
        .unwrap()["events"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
#[ignore = "requires the isolated database created by deploy/verify.sh"]
async fn cancelled_calendar_events_with_or_without_start_can_be_restored() {
    let host = StorageHost::connect(
        &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
        &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
    )
    .await
    .unwrap();
    let calendar = google::Kind::Calendar;
    host.provision(&calendar.manifest()).await.unwrap();
    Timeline::initialize(&host).await.unwrap();
    let tenant = Uuid::new_v4();
    let source = host
        .grant(tenant, calendar.module(), &[Grant::read_write("events")])
        .await
        .unwrap();
    let timeline = Timeline::new(&host);
    let links = ModuleLinks(&host);
    let request = serde_json::from_value(json!({
        "source": {"module": calendar.module(), "export": "activity", "instance_id": source.instance_id()},
        "target_module": "timeline", "input": "activity"
    })).unwrap();
    let link = links.create(tenant, request).await.unwrap();
    let start = Some("2026-12-11T09:00:00Z");
    let record = store_calendar_event(&source, 1, "confirmed", start).await;
    links.deliver().await.unwrap();
    let initial = events(&timeline, tenant, link.id).await;
    assert_eq!(initial.len(), 1);
    let event_id = initial[0]["event"]["id"].clone();

    for (cancel_revision, cancelled_start) in [(2, None), (4, start)] {
        store_calendar_event(&source, cancel_revision, "cancelled", cancelled_start).await;
        links.deliver().await.unwrap();
        assert!(events(&timeline, tenant, link.id).await.is_empty());
        // A retry after the receiver committed must leave the projection withdrawn.
        links
            .deliver_one(tenant, &link, "events".into(), record)
            .await
            .unwrap();
        assert!(events(&timeline, tenant, link.id).await.is_empty());
        store_calendar_event(&source, cancel_revision + 1, "confirmed", start).await;
        links.deliver().await.unwrap();
        let restored = events(&timeline, tenant, link.id).await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["event"]["id"], event_id);
        assert_eq!(restored[0]["event"]["title"], "Meeting");
    }
}
