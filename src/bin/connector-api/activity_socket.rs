use std::{collections::HashMap, time::Duration};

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
    let mut status_changed = false;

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
                    Activity::CanvasActivity { from, to, operation, count, .. } => {
                        let key = (from.clone(), *to, *operation);
                        pending.entry(key).and_modify(|entry| {
                            if let Activity::CanvasActivity { count: total, .. } = entry {
                                *total = total.saturating_add(*count);
                            }
                        }).or_insert(event.activity);
                    }
                    Activity::ConnectorStatus => status_changed = true,
                }
            }
            _ = batch.tick(), if status_changed || !pending.is_empty() => {
                for activity in pending.drain().map(|(_, activity)| activity)
                    .chain(status_changed.then_some(Activity::ConnectorStatus)) {
                    let Ok(json) = serde_json::to_string(&activity) else { return; };
                    if !send(&mut socket, Message::Text(json.into())).await { return; }
                }
                status_changed = false;
            }
        }
    }
}
