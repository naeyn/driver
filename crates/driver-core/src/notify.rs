//! Notification fan-out. Every notification is serialized once and broadcast to all
//! connections; each connection filters by its `subscribe` params.

use std::sync::Arc;

use driver_proto::methods::SubscribeParams;
use driver_proto::{Notification, NotificationMethod, ProjectId, SessionId};
use tokio::sync::broadcast;

/// Capacity of the broadcast ring. A connection that falls further behind gets a
/// `lagged` notification.
const CAPACITY: usize = 4096;

/// One serialized notification plus what the filter needs.
#[derive(Debug)]
pub struct Outgoing {
    /// `event` notification (only sent with `subscribe { events: true }`).
    pub is_event: bool,
    pub project: Option<ProjectId>,
    pub session: Option<SessionId>,
    /// The JSON-RPC line.
    pub line: String,
}

impl Outgoing {
    /// Whether a connection with this subscription receives the notification.
    pub fn matches(&self, sub: &SubscribeParams) -> bool {
        if let (Some(filter), Some(p)) = (&sub.project_ids, &self.project) {
            if !filter.contains(p) {
                return false;
            }
        }
        if self.is_event {
            if !sub.events {
                return false;
            }
            if let (Some(filter), Some(s)) = (&sub.session_ids, &self.session) {
                if !filter.contains(s) {
                    return false;
                }
            }
        }
        true
    }
}

/// Broadcast bus for notifications.
#[derive(Clone)]
pub struct Bus {
    tx: broadcast::Sender<Arc<Outgoing>>,
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl Bus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CAPACITY);
        Bus { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Outgoing>> {
        self.tx.subscribe()
    }

    /// Publish a typed notification.
    pub fn publish<N: NotificationMethod>(
        &self,
        project: Option<&ProjectId>,
        session: Option<&SessionId>,
        params: &N::Params,
    ) {
        let params = match serde_json::to_value(params) {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("cannot serialize notification {}: {e}", N::NAME);
                return;
            }
        };
        let line =
            driver_proto::Message::Notification(Notification::new(N::NAME, params)).to_line();
        let out = Outgoing {
            is_event: N::NAME == driver_proto::notifications::EventAppended::NAME,
            project: project.cloned(),
            session: session.cloned(),
            line,
        };
        // No receivers is fine.
        let _ = self.tx.send(Arc::new(out));
    }
}
