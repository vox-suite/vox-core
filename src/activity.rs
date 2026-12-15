use serde::Serialize;
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Activity {
    CanvasActivity {
        id: Uuid,
        edge_id: String,
        instance_id: Uuid,
        from: String,
        to: &'static str,
        operation: &'static str,
        count: u32,
    },
    ConnectorStatus,
    MeetingChanged {
        id: Uuid,
    },
    ConnectorRunProgress {
        module: &'static str,
    },
    AgentTrace {
        #[serde(flatten)]
        step: AgentTrace,
    },
    ConnectorEvent {
        module: &'static str,
        capability: &'static str,
        listener: Option<&'static str>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum AgentTrace {
    Discover,
    Invoke {
        module: &'static str,
        capability: &'static str,
        from_agent: bool,
    },
}

#[derive(Clone, Debug)]
pub struct TenantActivity {
    pub tenant: Uuid,
    pub activity: Activity,
}

#[derive(Clone)]
pub(crate) struct ActivityBus(broadcast::Sender<TenantActivity>);

impl Default for ActivityBus {
    fn default() -> Self {
        Self(broadcast::channel(256).0)
    }
}

impl ActivityBus {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<TenantActivity> {
        self.0.subscribe()
    }

    pub(crate) fn publish(&self, tenant: Uuid, activity: Activity) {
        let _ = self.0.send(TenantActivity { tenant, activity });
    }
}
