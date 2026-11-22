//! In-process lifecycle event bus (container install/start/stop progress).
//! Replaces the Node `EventEmitter` module.

use serde::Serialize;
use tokio::sync::broadcast;

#[derive(Clone, Debug, Serialize)]
pub struct ContainerEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub message: String,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<(String, ContainerEvent)>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(4096);
        EventBus { tx }
    }

    pub fn emit(&self, container_id: &str, kind: &str, message: impl Into<String>) {
        // A send error only means nobody is listening, which is fine.
        let _ = self.tx.send((
            container_id.to_string(),
            ContainerEvent {
                kind: kind.to_string(),
                message: message.into(),
            },
        ));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, ContainerEvent)> {
        self.tx.subscribe()
    }
}
