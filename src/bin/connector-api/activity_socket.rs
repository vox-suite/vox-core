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
    let lifetime = session_lifetime(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok()),
    );
    upgrade
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| stream(Channel::Socket(socket), tenant, receiver, lifetime))
}

// Both handlers validate with Supabase before using exp to shorten the session.
fn session_lifetime(authorization: Option<&str>) -> Duration {
    let expiry = authorization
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
    Duration::from_secs(seconds)
}

enum Channel {
    Socket(WebSocket),
    Http3(wtransport::Connection, wtransport::SendStream),
}

impl Channel {
    async fn alive(&mut self) -> bool {
        match self {
            Self::Socket(socket) => matches!(
                socket.recv().await,
                Some(Ok(Message::Pong(_) | Message::Ping(_)))
            ),
            Self::Http3(connection, _) => {
                connection.closed().await;
                false
            }
        }
    }

    async fn send(&mut self, data: Option<String>) -> bool {
        timeout(Duration::from_secs(3), async {
            match self {
                Self::Socket(socket) => socket
                    .send(match data {
                        Some(json) => Message::Text(json.into()),
                        None => Message::Ping(Vec::new().into()),
                    })
                    .await
                    .is_ok(),
                Self::Http3(_, stream) => {
                    let mut line = data.unwrap_or_default();
                    line.push('\n');
                    stream.write_all(line.as_bytes()).await.is_ok()
                }
            }
        })
        .await
        .unwrap_or(false)
    }
}

pub(super) async fn start_http3(state: AppState) -> Result<(), Box<dyn std::error::Error>> {
    let Some(bind) = std::env::var_os("VOX_ACTIVITY_UDP_BIND") else {
        return Ok(());
    };
    let identity = wtransport::Identity::load_pemfiles(
        std::env::var("VOX_ACTIVITY_CERT")?,
        std::env::var("VOX_ACTIVITY_KEY")?,
    )
    .await?;
    let config = wtransport::ServerConfig::builder()
        .with_bind_address(bind.to_str().ok_or("invalid UDP address")?.parse()?)
        .with_identity(identity)
        .build();
    let endpoint = wtransport::Endpoint::server(config)?;
    eprintln!(
        "Activity WebTransport listening on {}",
        endpoint.local_addr()?
    );
    tokio::spawn(serve_http3(state, endpoint));
    Ok(())
}

pub(super) async fn serve_http3(
    state: AppState,
    endpoint: wtransport::Endpoint<wtransport::endpoint::endpoint_side::Server>,
) {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(256));
    loop {
        let incoming = endpoint.accept().await;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let state = state.clone();
        tokio::spawn(async move {
            let _slot = slot;
            if let Ok(Some((channel, tenant, receiver, lifetime))) =
                timeout(Duration::from_secs(12), accept_http3(&state, incoming)).await
            {
                stream(channel, tenant, receiver, lifetime).await;
            }
        });
    }
}

async fn accept_http3(
    state: &AppState,
    incoming: wtransport::endpoint::IncomingSession,
) -> Option<(Channel, Uuid, broadcast::Receiver<TenantActivity>, Duration)> {
    let request = incoming.await.ok()?;
    if request.path() != "/v1/canvas/activity" {
        request.not_found().await;
        return None;
    }
    let authorization = request.headers().get("authorization").map(String::as_str);
    let Some(token) = authorization
        .and_then(|h| h.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty())
    else {
        request.forbidden().await;
        return None;
    };
    let Ok(user) = super::SupabaseUser::authenticate(state, token).await else {
        request.forbidden().await;
        return None;
    };
    let lifetime = session_lifetime(authorization);
    let receiver = state.service.subscribe_activity();
    let connection = request.accept().await.ok()?;
    let channel = open_http3(connection).await?;
    Some((channel, user.id, receiver, lifetime))
}

async fn open_http3(connection: wtransport::Connection) -> Option<Channel> {
    let mut output = connection.open_uni().await.ok()?.await.ok()?;
    // Send a blank heartbeat immediately so the client can observe the stream.
    output.write_all(b"\n").await.ok()?;
    Some(Channel::Http3(connection, output))
}

async fn stream(
    mut socket: Channel,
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
                if !socket.send(None).await { return; }
            }
            alive = socket.alive() => {
                if !alive { return; }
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
                        if !socket.send(Some(json)).await { return; }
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
                    if !socket.send(Some(json)).await { return; }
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
                        stream(
                            Channel::Socket(socket),
                            tenant,
                            receiver,
                            Duration::from_secs(5),
                        )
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
    #[tokio::test]
    async fn webtransport_delivers_only_matching_task_events() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use wtransport::{
            ClientConfig, Endpoint, Identity, ServerConfig, endpoint::ConnectOptions,
        };
        let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
        let hash = identity.certificate_chain().as_slice()[0].hash();
        let server = Endpoint::server(
            ServerConfig::builder()
                .with_bind_address("127.0.0.1:0".parse().unwrap())
                .with_identity(identity)
                .build(),
        )
        .unwrap();
        let url = format!(
            "https://{}/v1/canvas/activity",
            server.local_addr().unwrap()
        );
        let client = Endpoint::client(
            ClientConfig::builder()
                .with_bind_default()
                .with_server_certificate_hashes([hash])
                .build(),
        )
        .unwrap();
        let (events, receiver) = broadcast::channel(16);
        let tenant = Uuid::new_v4();
        let handle = tokio::spawn(async move {
            let request = server.accept().await.await.unwrap();
            assert_eq!(request.path(), "/v1/canvas/activity");
            assert_eq!(request.headers()["authorization"], "Bearer fixture");
            let channel = open_http3(request.accept().await.unwrap()).await.unwrap();
            stream(channel, tenant, receiver, Duration::from_secs(5)).await;
        });
        let connection = client
            .connect(
                ConnectOptions::builder(url)
                    .add_header("authorization", "Bearer fixture")
                    .build(),
            )
            .await
            .unwrap();
        let mut lines = BufReader::new(connection.accept_uni().await.unwrap()).lines();
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "");
        for owner in [Uuid::new_v4(), tenant, tenant] {
            events
                .send(TenantActivity {
                    tenant: owner,
                    activity: Activity::CanvasActivity {
                        id: Uuid::new_v4(),
                        edge_id: "tasks".into(),
                        instance_id: Uuid::new_v4(),
                        from: "tasks".into(),
                        to: "database",
                        operation: "storage.write",
                        count: 1,
                    },
                })
                .unwrap();
        }
        let line = timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["type"], "canvas_activity");
        assert_eq!(event["from"], "tasks");
        assert_eq!(event["count"], 2);
        connection.close(0u32.into(), b"done");
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }
}
