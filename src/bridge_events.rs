//! Bridge event bus — unified event stream for inbound messages, outbound status,
//! and delivery receipts. Backed by `tokio::sync::broadcast`.
//!
//! Consumers:
//! - Library callers via `WhatsAppBridge::subscribe_events()`
//! - SSE endpoint via `/api/events`
//! - Internal waiters (e.g. `send_message_with_id` waiting for send completion)

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::bridge::WhatsAppInbound;
use crate::storage::LabelRow;

/// Capacity of the broadcast channel. Slow receivers that fall behind
/// this many events will get `Lagged` and should reconnect.
const EVENT_BUS_CAPACITY: usize = 2048;

/// Unified bridge event envelope.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[allow(dead_code)] // Heartbeat constructed by SSE handler in api.rs, not bridge itself
pub enum BridgeEvent {
    /// An inbound WhatsApp message or status update.
    Inbound(Arc<WhatsAppInbound>),
    /// Status change for an outbound job (queued → sending → sent → delivered → read).
    OutboundStatus(OutboundStatusEvent),
    /// WhatsApp or local label/tag definition or chat association changed.
    LabelUpdate(LabelUpdateEvent),
    /// An audio message was transcribed with Whisper.
    Transcription(TranscriptionEvent),
    /// Periodic heartbeat for keepalive (SSE clients).
    Heartbeat,
}

/// Event emitted when a label definition or chat-label association changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LabelUpdateEvent {
    pub label_id: String,
    pub chat_jid: Option<String>,
    pub labeled: Option<bool>,
    pub label: Option<LabelRow>,
}

/// Event emitted when an audio message has been transcribed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionEvent {
    pub chat_jid: String,
    pub message_id: String,
    pub text: String,
}

/// Status update for an outbound job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundStatusEvent {
    /// The queue row ID returned by `enqueue_job()`.
    pub job_id: i64,
    /// Current state of the job.
    pub state: OutboundJobState,
    /// WhatsApp message ID (available after successful send).
    pub wa_message_id: Option<String>,
    /// Error message (if state is Failed).
    pub error: Option<String>,
}

/// Lifecycle states for an outbound job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(dead_code)] // Queued + Expired are valid states for SSE consumers / downstream crates
#[serde(rename_all = "snake_case")]
pub enum OutboundJobState {
    Queued,
    Sending,
    Sent,
    Delivered,
    Read,
    Played,
    Failed,
    Expired,
}

/// Delivery status for inbound receipt events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Sent,
    Delivered,
    Read,
    Played,
    Failed,
    Unknown,
}

impl std::fmt::Display for OutboundJobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queued => f.write_str("queued"),
            Self::Sending => f.write_str("sending"),
            Self::Sent => f.write_str("sent"),
            Self::Delivered => f.write_str("delivered"),
            Self::Read => f.write_str("read"),
            Self::Played => f.write_str("played"),
            Self::Failed => f.write_str("failed"),
            Self::Expired => f.write_str("expired"),
        }
    }
}

impl std::fmt::Display for DeliveryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sent => f.write_str("sent"),
            Self::Delivered => f.write_str("delivered"),
            Self::Read => f.write_str("read"),
            Self::Played => f.write_str("played"),
            Self::Failed => f.write_str("failed"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Create a new event bus (sender + initial receiver).
pub fn new_event_bus() -> (broadcast::Sender<Arc<BridgeEvent>>, broadcast::Receiver<Arc<BridgeEvent>>) {
    broadcast::channel(EVENT_BUS_CAPACITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_event_bus_send_receive() {
        let (tx, mut rx) = new_event_bus();
        tx.send(Arc::new(BridgeEvent::Heartbeat)).unwrap();
        let evt = rx.recv().await.unwrap();
        assert!(matches!(*evt, BridgeEvent::Heartbeat));
    }

    #[tokio::test]
    async fn test_outbound_status_serde() {
        let evt = OutboundStatusEvent {
            job_id: 42,
            state: OutboundJobState::Sent,
            wa_message_id: Some("ABC123".to_string()),
            error: None,
        };
        let json = serde_json::to_string(&evt).unwrap();
        assert!(json.contains("\"state\":\"sent\""));
        assert!(json.contains("\"job_id\":42"));
    }
}
