use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use tokio::{
    sync::broadcast,
    time::{Instant, MissedTickBehavior, interval_at, sleep, timeout},
};
use uuid::Uuid;
use vox_core::activity::{Activity, TenantActivity};

use super::{AppState, Tenant};

const BATCH: Duration = Duration::from_millis(250);

pub(super) async fn connect(
    State(state): State<AppState>,
    Tenant(tenant): Tenant,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let receiver = state.service.subscribe_activity();
    // Tenant already validated the token with Supabase before this handler runs.
    let expiry = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split('.').nth(1))
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<serde_json::Value>(&payload).ok())
        .and_then(|claims| claims["exp"].as_i64());
    let seconds = expiry
        .map(|expiry| {
            expiry
                .saturating_sub(chrono::Utc::now().timestamp())
                .clamp(0, 300) as u64
        })
        .unwrap_or(300);
    upgrade
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| stream(socket, tenant, receiver, Duration::from_secs(seconds)))
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(Duration::from_secs(3), socket.send(message)).await,
        Ok(Ok(()))
    )
}

async fn stream(
    mut socket: WebSocket,
    tenant: Uuid,
    mut receiver: broadcast::Receiver<TenantActivity>,
    max_lifetime: Duration,
) {
    let mut batch = interval_at(Instant::now() + BATCH, BATCH);
    batch.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let keepalive = Duration::from_secs(20);
    let mut heartbeat = interval_at(Instant::now() + keepalive, keepalive);
    let lifetime = sleep(max_lifetime);
    tokio::pin!(lifetime);
    let mut pending = HashMap::new();
    let mut pending_events = Vec::new();
    let mut status_changed = false;
    let mut pending_runs = HashSet::new();
    let mut pending_meetings = HashSet::new();

    loop {
        tokio::select! {
            _ = &mut lifetime => return,
            _ = heartbeat.tick() => {
                if !send(&mut socket, Message::Ping(Vec::new().into())).await { return; }
            }
            incoming = socket.recv() => {
                if !matches!(incoming, Some(Ok(Message::Pong(_) | Message::Ping(_)))) { return; }
            }
            event = receiver.recv() => {
                let Ok(event) = event else { return; };
                if event.tenant != tenant { continue; }
                match &event.activity {
                    Activity::CanvasActivity { edge_id, operation, count, .. } => {
                        let key = (edge_id.clone(), *operation);
                        pending.entry(key).and_modify(|entry| {
                            if let Activity::CanvasActivity { count: total, .. } = entry {
                                *total = total.saturating_add(*count);
                            }
                        }).or_insert(event.activity);
                    }
                    Activity::ConnectorStatus => status_changed = true,
                    Activity::MeetingChanged { id } => { pending_meetings.insert(*id); }
                    Activity::ConnectorRunProgress { module } => { pending_runs.insert(*module); }
                    Activity::ConnectorEvent { module, capability, listener } => {
                        let key = (*module, *capability, *listener);
                        if !pending_events.contains(&key) {
                            pending_events.push(key);
                        }
                    }
                    Activity::AgentTrace { .. } => {
                        let Ok(json) = serde_json::to_string(&event.activity) else { return; };
                        if !send(&mut socket, Message::Text(json.into())).await { return; }
                    }
                }
            }
            _ = batch.tick(), if status_changed || !pending.is_empty() || !pending_events.is_empty() || !pending_runs.is_empty() || !pending_meetings.is_empty() => {
                for activity in pending.drain().map(|(_, activity)| activity)
                    .chain(pending_events.drain(..).map(|(module, capability, listener)| {
                        Activity::ConnectorEvent { module, capability, listener }
                    }))
                    .chain(pending_runs.drain().map(|module| Activity::ConnectorRunProgress { module }))
                    .chain(pending_meetings.drain().map(|id| Activity::MeetingChanged { id }))
                    .chain(status_changed.then_some(Activity::ConnectorStatus)) {
                    let Ok(json) = serde_json::to_string(&activity) else { return; };
                    if !send(&mut socket, Message::Text(json.into())).await { return; }
                }
                status_changed = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Path, routing::get};
    use futures_util::StreamExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::connect_async;
    use vox_core::activity::AgentTrace;

    #[tokio::test]
    async fn streams_activity_only_to_the_owning_tenant() {
        let (events, _) = broadcast::channel(8);
        let send_events = events.clone();
        let routes = Router::new().route(
            "/{tenant}",
            get(move |Path(tenant), upgrade: WebSocketUpgrade| {
                let receiver = events.subscribe();
                async move {
                    upgrade.on_upgrade(move |socket| {
                        stream(socket, tenant, receiver, Duration::from_secs(5))
                    })
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let tenant = Uuid::new_v4();
        let (mut owner, _) = connect_async(format!("ws://{address}/{tenant}"))
            .await
            .unwrap();
        let (mut other, _) = connect_async(format!("ws://{address}/{}", Uuid::new_v4()))
            .await
            .unwrap();

        for (step, expected) in [
            (
                AgentTrace::Discover,
                serde_json::json!({"type":"agent_trace", "phase":"discover"}),
            ),
            (
                AgentTrace::Invoke {
                    module: "orchestrator",
                    capability: "get_utc_time",
                    from_agent: true,
                },
                serde_json::json!({
                    "type":"agent_trace", "phase":"invoke", "module":"orchestrator", "capability":"get_utc_time", "from_agent":true
                }),
            ),
        ] {
            send_events
                .send(TenantActivity {
                    tenant,
                    activity: Activity::AgentTrace { step },
                })
                .unwrap();
            let frame = timeout(Duration::from_secs(1), owner.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let actual: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(actual, expected);
        }
        let id = Uuid::new_v4();
        send_events
            .send(TenantActivity {
                tenant,
                activity: Activity::MeetingChanged { id },
            })
            .unwrap();
        let event = timeout(Duration::from_secs(1), owner.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(event.to_text().unwrap()).unwrap(),
            serde_json::json!({"type": "meeting_changed", "id": id})
        );
        assert!(
            timeout(Duration::from_millis(50), other.next())
                .await
                .is_err()
        );
    }
}
