//! Slack Socket Mode: one websocket, no public URL.
//!
//! Owner: the Slack engineer.
//! Implements no trait. Consumes `traits::SlackApi` (for `socket_url`) and sends `SocketEvent`s to
//! the daemon over a channel.
//!
//! Behavior:
//! - Connect to the URL from `apps.connections.open`. Every envelope with an `envelope_id` is
//!   acked at once, before any work, with `{"envelope_id": ...}`.
//! - `events_api` envelopes carry bot events (`message.im` to the bot) and user events
//!   (`message.channels`, `message.groups`, `message.im`, `message.mpim` for every conversation the
//!   owner is in). Both become `SocketEvent::Message`; `intake.rs` decides what they mean.
//!   Which kind it was is told by `authorizations[].is_bot` and the `event_context`.
//! - `interactive` envelopes carry `block_actions` (card taps) and `view_submission` (Edit and
//!   Answer modals). They are parsed with `cards.rs`.
//! - `disconnect` envelopes and closed sockets reconnect with a fresh URL, with backoff from 1
//!   second up to 5 minutes, reset after a minute of healthy connection.
//! - Slack pings; the client answers pongs. When nothing arrives for 2 minutes the socket is
//!   treated as dead and reconnected.
//! - Reconnects emit `SocketEvent::Connected` so the daemon can run a sweep to catch the gap.

#![allow(unused_variables, unused_mut, dead_code)] // Stubs: remove once implemented.

use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::model::{CardAction, CardSubmission, SlackDelivery, SlackMessage};
use crate::traits::SlackApi;

/// The longest wait between reconnect attempts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// A socket with no traffic for this long is treated as dead.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);

/// What the socket hands to the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum SocketEvent {
    /// Connected or reconnected. The daemon runs a sweep after a reconnect.
    Connected { reconnect: bool },
    /// A message event. `delivery` is `BotEvent` or `UserEvent`.
    Message {
        message: SlackMessage,
        delivery: SlackDelivery,
        /// The team the event was delivered for, from the envelope.
        team_id: String,
    },
    /// A button tap on a card.
    Action(CardAction),
    /// A submitted Edit or Answer modal.
    Submission(CardSubmission),
    /// The socket dropped. The client is reconnecting.
    Disconnected { reason: String },
}

/// A decoded Socket Mode envelope.
#[derive(Debug, Clone, PartialEq)]
pub enum Envelope {
    Hello,
    /// Slack asks the client to reconnect.
    Disconnect {
        reason: String,
    },
    /// An envelope with a payload. Ack `envelope_id` first.
    Payload {
        envelope_id: String,
        kind: EnvelopeKind,
        payload: serde_json::Value,
    },
}

/// The `type` of an envelope with a payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeKind {
    EventsApi,
    Interactive,
    SlashCommands,
    /// Anything else. Acked and ignored.
    Other,
}

#[derive(Debug, thiserror::Error)]
pub enum SocketError {
    #[error("envelope is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("envelope has an unexpected shape: {0}")]
    Shape(String),
    #[error(transparent)]
    Api(#[from] crate::traits::ApiError),
    #[error("websocket: {0}")]
    Websocket(String),
}

/// Parses one text frame.
pub fn parse_envelope(text: &str) -> Result<Envelope, SocketError> {
    todo!()
}

/// The ack frame for an envelope.
pub fn ack_frame(envelope_id: &str) -> String {
    serde_json::json!({ "envelope_id": envelope_id }).to_string()
}

/// Turns an envelope payload into the event for the daemon. `None` for envelopes standin ignores,
/// such as message edits, joins, and reactions.
pub fn to_socket_event(kind: EnvelopeKind, payload: &serde_json::Value) -> Option<SocketEvent> {
    todo!()
}

/// The next reconnect wait: double the last one, at least 1 second, at most `MAX_BACKOFF`.
pub fn next_backoff(last: Option<Duration>) -> Duration {
    todo!()
}

/// Runs the socket until `shutdown` turns true. Reconnects on its own and never returns an error
/// for a dropped connection; it returns an error only when the app token is rejected.
pub async fn run(
    api: &dyn SlackApi,
    events: mpsc::Sender<SocketEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), SocketError> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_frame_carries_the_envelope_id() {
        assert_eq!(ack_frame("abc"), r#"{"envelope_id":"abc"}"#);
    }
}
