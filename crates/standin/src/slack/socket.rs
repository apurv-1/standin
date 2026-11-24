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
//!   Answer modals). They are parsed with `cards.rs`. An empty modal submission is answered in its
//!   ack with an error under the input, and is not passed on.
//! - `disconnect` envelopes and closed sockets reconnect with a fresh URL, with backoff from 1
//!   second up to 5 minutes, reset after a minute of healthy connection.
//! - Slack pings; the client answers pongs. When nothing arrives for 2 minutes the socket is
//!   treated as dead and reconnected.
//! - Reconnects emit `SocketEvent::Connected` so the daemon can run a sweep to catch the gap.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::cards;
use super::intake::HUMAN_SUBTYPES;
use super::web::parse_message;
use crate::model::{CardAction, CardSubmission, SlackDelivery, SlackMessage};
use crate::traits::{ApiError, SlackApi};

/// The longest wait between reconnect attempts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// A socket with no traffic for this long is treated as dead.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// A connection that lasted this long was healthy, so the backoff starts over.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// The websocket handshake gives up after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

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
    let value: Value = serde_json::from_str(text)?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| SocketError::Shape("no type".into()))?;
    match kind {
        "hello" => return Ok(Envelope::Hello),
        "disconnect" => {
            let reason = value
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("disconnect")
                .to_owned();
            return Ok(Envelope::Disconnect { reason });
        }
        _ => {}
    }
    let envelope_id = value
        .get("envelope_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| SocketError::Shape(format!("{kind} envelope without envelope_id")))?
        .to_owned();
    let kind = match kind {
        "events_api" => EnvelopeKind::EventsApi,
        "interactive" => EnvelopeKind::Interactive,
        "slash_commands" => EnvelopeKind::SlashCommands,
        _ => EnvelopeKind::Other,
    };
    Ok(Envelope::Payload {
        envelope_id,
        kind,
        payload: value.get("payload").cloned().unwrap_or(Value::Null),
    })
}

/// The ack frame for an envelope.
pub fn ack_frame(envelope_id: &str) -> String {
    serde_json::json!({ "envelope_id": envelope_id }).to_string()
}

/// The ack frame for an envelope, with a response payload.
pub fn ack_frame_with(envelope_id: &str, payload: Value) -> String {
    serde_json::json!({ "envelope_id": envelope_id, "payload": payload }).to_string()
}

/// The ack for one envelope. An empty modal submission gets an error under its input, so the
/// modal stays open; everything else gets a plain ack.
pub fn ack_for(envelope_id: &str, kind: EnvelopeKind, payload: &Value) -> String {
    if kind == EnvelopeKind::Interactive
        && let Ok(submission) = cards::parse_view_submission(payload)
        && submission.text.is_empty()
    {
        return ack_frame_with(envelope_id, cards::empty_submission_errors());
    }
    ack_frame(envelope_id)
}

/// True when the event was delivered for the bot rather than for the owner's user token.
fn delivered_to_bot(payload: &Value) -> bool {
    payload
        .get("authorizations")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|a| a.get("is_bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Turns an envelope payload into the event for the daemon. `None` for envelopes standin ignores,
/// such as message edits, joins, and reactions.
pub fn to_socket_event(kind: EnvelopeKind, payload: &serde_json::Value) -> Option<SocketEvent> {
    match kind {
        EnvelopeKind::EventsApi => {
            let event = payload.get("event")?;
            if event.get("type").and_then(Value::as_str) != Some("message") {
                return None;
            }
            let message = parse_message(event, "")?;
            if message
                .subtype
                .as_deref()
                .is_some_and(|s| !HUMAN_SUBTYPES.contains(&s))
            {
                return None;
            }
            let team_id = payload
                .get("team_id")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())?
                .to_owned();
            let delivery = if delivered_to_bot(payload) {
                SlackDelivery::BotEvent
            } else {
                SlackDelivery::UserEvent
            };
            Some(SocketEvent::Message {
                message,
                delivery,
                team_id,
            })
        }
        EnvelopeKind::Interactive => match payload.get("type").and_then(Value::as_str)? {
            "block_actions" => match cards::parse_block_action(payload) {
                Ok(action) => Some(SocketEvent::Action(action)),
                Err(err) => {
                    tracing::debug!(error = %err, "ignored a block action");
                    None
                }
            },
            "view_submission" => match cards::parse_view_submission(payload) {
                Ok(submission) if !submission.text.is_empty() => {
                    Some(SocketEvent::Submission(submission))
                }
                Ok(_) => None,
                Err(err) => {
                    tracing::debug!(error = %err, "ignored a view submission");
                    None
                }
            },
            _ => None,
        },
        EnvelopeKind::SlashCommands | EnvelopeKind::Other => None,
    }
}

/// The next reconnect wait: double the last one, at least 1 second, at most `MAX_BACKOFF`.
pub fn next_backoff(last: Option<Duration>) -> Duration {
    match last {
        None => Duration::from_secs(1),
        Some(last) => last
            .saturating_mul(2)
            .clamp(Duration::from_secs(1), MAX_BACKOFF),
    }
}

/// How one connection ended.
enum Ended {
    /// `shutdown` turned true, or the daemon dropped its receiver.
    Stop,
    /// The connection dropped. Reconnect.
    Dropped(String),
}

/// Waits until `shutdown` is true. Returns at once when the sender is gone, because nothing could
/// ever stop the socket after that.
async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Serves one open websocket until it drops or standin stops.
async fn serve<S>(
    ws: &mut S,
    events: &mpsc::Sender<SocketEvent>,
    shutdown: &mut watch::Receiver<bool>,
) -> Ended
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    loop {
        let frame = tokio::select! {
            _ = shutdown_requested(shutdown) => {
                let _ = ws.close().await;
                return Ended::Stop;
            }
            frame = tokio::time::timeout(IDLE_TIMEOUT, ws.next()) => frame,
        };
        let text = match frame {
            Err(_) => return Ended::Dropped("no traffic for two minutes".into()),
            Ok(None) => return Ended::Dropped("socket closed".into()),
            Ok(Some(Err(err))) => return Ended::Dropped(format!("websocket: {err}")),
            Ok(Some(Ok(WsMessage::Text(text)))) => text,
            Ok(Some(Ok(WsMessage::Close(frame)))) => {
                let reason = frame.map_or_else(|| "closed".to_owned(), |f| f.reason.to_string());
                return Ended::Dropped(format!("closed by Slack: {reason}"));
            }
            // Pongs to Slack's pings are sent by tungstenite on the next read or write.
            Ok(Some(Ok(_))) => continue,
        };
        let envelope = match parse_envelope(text.as_str()) {
            Ok(envelope) => envelope,
            Err(err) => {
                tracing::warn!(error = %err, "ignored a Socket Mode frame");
                continue;
            }
        };
        match envelope {
            Envelope::Hello => {}
            Envelope::Disconnect { reason } => {
                return Ended::Dropped(format!("Slack asked to reconnect: {reason}"));
            }
            Envelope::Payload {
                envelope_id,
                kind,
                payload,
            } => {
                // Ack first: Slack retries an envelope that is not acked within three seconds.
                let ack = ack_for(&envelope_id, kind, &payload);
                if let Err(err) = ws.send(WsMessage::text(ack)).await {
                    return Ended::Dropped(format!("could not ack: {err}"));
                }
                if let Some(event) = to_socket_event(kind, &payload)
                    && events.send(event).await.is_err()
                {
                    return Ended::Stop;
                }
            }
        }
    }
}

/// Sleeps for `wait`, or returns true early when standin stops.
async fn sleep_or_stop(wait: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = shutdown_requested(shutdown) => true,
        _ = tokio::time::sleep(wait) => false,
    }
}

/// Runs the socket until `shutdown` turns true. Reconnects on its own and never returns an error
/// for a dropped connection; it returns an error only when the app token is rejected.
pub async fn run(
    api: &dyn SlackApi,
    events: mpsc::Sender<SocketEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), SocketError> {
    let mut backoff: Option<Duration> = None;
    let mut connected_before = false;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let reason = match api.socket_url().await {
            Err(ApiError::Auth(code)) => return Err(SocketError::Api(ApiError::Auth(code))),
            Err(err) => format!("apps.connections.open: {err}"),
            Ok(url) => {
                let connect = tokio_tungstenite::connect_async(url.as_str());
                match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
                    Err(_) => "websocket handshake timed out".to_owned(),
                    Ok(Err(err)) => format!("websocket connect: {err}"),
                    Ok(Ok((mut ws, _))) => {
                        let since = Instant::now();
                        let connected = SocketEvent::Connected {
                            reconnect: connected_before,
                        };
                        connected_before = true;
                        if events.send(connected).await.is_err() {
                            return Ok(());
                        }
                        tracing::info!("Slack socket connected");
                        match serve(&mut ws, &events, &mut shutdown).await {
                            Ended::Stop => return Ok(()),
                            Ended::Dropped(reason) => {
                                if since.elapsed() >= HEALTHY_AFTER {
                                    backoff = None;
                                }
                                reason
                            }
                        }
                    }
                }
            }
        };
        tracing::warn!(%reason, "Slack socket down, reconnecting");
        if events
            .send(SocketEvent::Disconnected {
                reason: reason.clone(),
            })
            .await
            .is_err()
        {
            return Ok(());
        }
        // A disconnect Slack asked for after a healthy connection reconnects at once.
        let wait = match backoff {
            None if reason.starts_with("Slack asked to reconnect") => Duration::ZERO,
            last => next_backoff(last),
        };
        backoff = Some(next_backoff(backoff));
        if sleep_or_stop(wait, &mut shutdown).await {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CardButton, SubmissionKind};
    use crate::slack::fakes::FakeSlack;
    use serde_json::json;
    use tokio::net::TcpListener;

    #[test]
    fn ack_frame_carries_the_envelope_id() {
        assert_eq!(ack_frame("abc"), r#"{"envelope_id":"abc"}"#);
    }

    #[test]
    fn envelopes_parse() {
        assert_eq!(
            parse_envelope(r#"{"type":"hello","num_connections":1}"#).unwrap(),
            Envelope::Hello
        );
        assert_eq!(
            parse_envelope(r#"{"type":"disconnect","reason":"refresh_requested"}"#).unwrap(),
            Envelope::Disconnect {
                reason: "refresh_requested".into()
            }
        );
        let Envelope::Payload {
            envelope_id, kind, ..
        } = parse_envelope(r#"{"type":"events_api","envelope_id":"e1","payload":{}}"#).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (envelope_id.as_str(), kind),
            ("e1", EnvelopeKind::EventsApi)
        );
        assert!(matches!(
            parse_envelope(r#"{"type":"new_thing","envelope_id":"e2"}"#).unwrap(),
            Envelope::Payload {
                kind: EnvelopeKind::Other,
                ..
            }
        ));
        assert!(parse_envelope("not json").is_err());
        assert!(parse_envelope(r#"{"type":"events_api"}"#).is_err());
        assert!(parse_envelope(r#"[1]"#).is_err());
    }

    fn message_payload(is_bot: bool, event: Value) -> Value {
        json!({
            "team_id": "T1",
            "event": event,
            "type": "event_callback",
            "authorizations": [{ "team_id": "T1", "user_id": "U1", "is_bot": is_bot }],
        })
    }

    #[test]
    fn message_events_carry_delivery_and_team() {
        let event = json!({ "type": "message", "channel": "D1", "user": "U1", "text": "hi", "ts": "1.2", "channel_type": "im" });
        let Some(SocketEvent::Message {
            message,
            delivery,
            team_id,
        }) = to_socket_event(
            EnvelopeKind::EventsApi,
            &message_payload(true, event.clone()),
        )
        else {
            panic!()
        };
        assert_eq!(delivery, SlackDelivery::BotEvent);
        assert_eq!(team_id, "T1");
        assert_eq!(message.channel, "D1");
        let Some(SocketEvent::Message { delivery, .. }) =
            to_socket_event(EnvelopeKind::EventsApi, &message_payload(false, event))
        else {
            panic!()
        };
        assert_eq!(delivery, SlackDelivery::UserEvent);
    }

    #[test]
    fn noise_is_dropped_at_the_socket() {
        let edit = json!({ "type": "message", "subtype": "message_changed", "channel": "C1", "ts": "1.2" });
        let join = json!({ "type": "message", "subtype": "channel_join", "channel": "C1", "ts": "1.2", "user": "U1" });
        let reaction = json!({ "type": "reaction_added", "user": "U1" });
        for event in [edit, join, reaction] {
            assert_eq!(
                to_socket_event(EnvelopeKind::EventsApi, &message_payload(false, event)),
                None
            );
        }
        let broadcast = json!({ "type": "message", "subtype": "thread_broadcast", "channel": "C1", "ts": "1.2", "user": "U1", "text": "x" });
        assert!(
            to_socket_event(EnvelopeKind::EventsApi, &message_payload(false, broadcast)).is_some()
        );
        let mut no_team = message_payload(
            false,
            json!({ "type": "message", "channel": "C1", "ts": "1.2" }),
        );
        no_team["team_id"] = json!(null);
        assert_eq!(to_socket_event(EnvelopeKind::EventsApi, &no_team), None);
        assert_eq!(
            to_socket_event(EnvelopeKind::SlashCommands, &json!({})),
            None
        );
        assert_eq!(to_socket_event(EnvelopeKind::EventsApi, &json!("x")), None);
    }

    fn tap() -> Value {
        json!({
            "type": "block_actions",
            "user": { "id": "U1", "team_id": "T1" },
            "trigger_id": "t",
            "container": { "message_ts": "1.2", "channel_id": "D1" },
            "actions": [{ "action_id": cards::REJECT_ACTION, "value": "4:1" }],
        })
    }

    fn submission(text: &str) -> Value {
        json!({
            "type": "view_submission",
            "user": { "id": "U1", "team_id": "T1" },
            "view": {
                "callback_id": cards::EDIT_CALLBACK,
                "private_metadata": "4:1",
                "state": { "values": { cards::MODAL_BLOCK: { cards::MODAL_INPUT: { "value": text } } } },
            },
        })
    }

    #[test]
    fn interactive_payloads_become_taps_and_submissions() {
        let Some(SocketEvent::Action(action)) = to_socket_event(EnvelopeKind::Interactive, &tap())
        else {
            panic!()
        };
        assert_eq!(action.button, CardButton::Reject);
        let Some(SocketEvent::Submission(s)) =
            to_socket_event(EnvelopeKind::Interactive, &submission("new"))
        else {
            panic!()
        };
        assert_eq!(s.kind, SubmissionKind::Edit);
        assert_eq!(
            to_socket_event(EnvelopeKind::Interactive, &submission("  ")),
            None
        );
        let empty_ack: Value =
            serde_json::from_str(&ack_for("e", EnvelopeKind::Interactive, &submission(" ")))
                .unwrap();
        assert_eq!(empty_ack["payload"]["response_action"], "errors");
        assert_eq!(
            ack_for("e", EnvelopeKind::Interactive, &submission("ok")),
            ack_frame("e")
        );
        assert_eq!(
            ack_for("e", EnvelopeKind::Interactive, &tap()),
            ack_frame("e")
        );
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        assert_eq!(next_backoff(None), Duration::from_secs(1));
        assert_eq!(
            next_backoff(Some(Duration::from_secs(1))),
            Duration::from_secs(2)
        );
        assert_eq!(next_backoff(Some(Duration::ZERO)), Duration::from_secs(1));
        assert_eq!(next_backoff(Some(Duration::from_secs(200))), MAX_BACKOFF);
        assert_eq!(next_backoff(Some(MAX_BACKOFF)), MAX_BACKOFF);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_rejected_app_token_stops_the_socket() {
        let api = FakeSlack::default();
        api.socket_urls
            .borrow_mut()
            .push(Err("invalid_auth".into()));
        let (tx, _rx) = mpsc::channel(8);
        let (_stop, shutdown) = watch::channel(false);
        assert!(matches!(
            run(&api, tx, shutdown).await,
            Err(SocketError::Api(ApiError::Auth(_)))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_while_waiting_to_reconnect_returns() {
        // No URLs: every attempt fails with a network error and waits.
        let api = FakeSlack::default();
        let (tx, mut rx) = mpsc::channel(8);
        let (stop, shutdown) = watch::channel(false);
        let socket = run(&api, tx, shutdown);
        let driver = async {
            assert!(matches!(
                rx.recv().await,
                Some(SocketEvent::Disconnected { .. })
            ));
            stop.send(true).unwrap();
        };
        let (result, ()) = tokio::join!(socket, driver);
        assert!(result.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn envelopes_are_acked_then_delivered_and_disconnects_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = url::Url::parse(&format!("ws://{addr}/link")).unwrap();
        let api = FakeSlack::default();
        api.socket_urls
            .borrow_mut()
            .extend([Ok(url.clone()), Ok(url)]);

        let server = async {
            // First connection: hello, one event, then a disconnect request.
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(WsMessage::text(r#"{"type":"hello"}"#))
                .await
                .unwrap();
            let envelope = json!({
                "type": "events_api",
                "envelope_id": "env-1",
                "payload": message_payload(false, json!({
                    "type": "message", "channel": "C1", "user": "U2", "text": "<@U1>", "ts": "1700000000.000100",
                })),
            });
            ws.send(WsMessage::text(envelope.to_string()))
                .await
                .unwrap();
            let ack = loop {
                match ws.next().await.unwrap().unwrap() {
                    WsMessage::Text(t) => break t.to_string(),
                    _ => continue,
                }
            };
            assert_eq!(ack, ack_frame("env-1"));
            ws.send(WsMessage::text(
                r#"{"type":"disconnect","reason":"refresh_requested"}"#,
            ))
            .await
            .unwrap();
            // Second connection: stays open until the client closes it.
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                if frame.is_close() {
                    break;
                }
            }
        };

        let (tx, mut rx) = mpsc::channel(8);
        let (stop, shutdown) = watch::channel(false);
        let socket = run(&api, tx, shutdown);
        let driver = async {
            assert_eq!(
                rx.recv().await,
                Some(SocketEvent::Connected { reconnect: false })
            );
            let Some(SocketEvent::Message { message, .. }) = rx.recv().await else {
                panic!()
            };
            assert_eq!(message.ts, "1700000000.000100");
            assert!(matches!(
                rx.recv().await,
                Some(SocketEvent::Disconnected { reason }) if reason.contains("refresh_requested")
            ));
            assert_eq!(
                rx.recv().await,
                Some(SocketEvent::Connected { reconnect: true })
            );
            stop.send(true).unwrap();
        };
        let (result, (), ()) = tokio::join!(socket, driver, server);
        assert!(result.is_ok());
    }
}
