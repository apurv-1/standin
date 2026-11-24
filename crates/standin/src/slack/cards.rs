//! Block Kit cards and modals, and parsing taps and submissions.
//!
//! Owner: the Slack engineer.
//! Implements no trait. Pure functions over `model::CardView`, used by `SlackNotifier` and
//! `socket.rs`.
//!
//! Card layout, ported from v1 `src/approvals/blocks.ts` and extended for v2:
//! - header: the action label and title (plain text, at most 150 characters),
//! - context: who asked, their tier, and the destination with a safe link,
//! - the exact final text in sections, escaped and cut to Slack's 3000 character section limit,
//!   with a truncation note; code fences are broken with a zero width space,
//! - the diff stat in a code block for push actions,
//! - open questions, then evidence with links, one line per claim,
//! - confidence and expiry in a context line,
//! - actions: Approve (primary), Edit, Reject (danger), and Answer when there are questions.
//!   Only `CardState::Pending` shows buttons; other states show a one-line status instead.
//! - Every mrkdwn object sets `verbatim: true`.
//! - A button's `value` is `<proposal id>:<version>`, so a tap on an old version is detected.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use crate::model::{CardAction, CardButton, CardSubmission, CardView, SubmissionKind};

pub const APPROVE_ACTION: &str = "standin_approve";
pub const EDIT_ACTION: &str = "standin_edit";
pub const REJECT_ACTION: &str = "standin_reject";
pub const ANSWER_ACTION: &str = "standin_answer";
pub const EDIT_CALLBACK: &str = "standin_edit_modal";
pub const ANSWER_CALLBACK: &str = "standin_answer_modal";
pub const MODAL_BLOCK: &str = "standin_text";
pub const MODAL_INPUT: &str = "standin_text_input";

/// Slack rejects a section, or a modal text input value, longer than this.
pub const SLACK_TEXT_LIMIT: usize = 3000;
/// Slack rejects a header longer than this.
pub const HEADER_LIMIT: usize = 150;
/// Slack allows at most this many blocks in a message.
pub const MAX_BLOCKS: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum CardError {
    #[error("payload has an unexpected shape: {0}")]
    Shape(String),
    #[error("unknown action id {0}")]
    UnknownAction(String),
}

/// The full message for a card: fallback text and blocks.
#[derive(Debug, Clone, PartialEq)]
pub struct CardMessage {
    pub text: String,
    pub blocks: serde_json::Value,
}

/// Builds the card message.
pub fn card_message(card: &CardView) -> CardMessage {
    todo!()
}

/// Builds the Edit modal (prefilled with the card text) or the Answer modal (with the questions).
/// `private_metadata` carries `<proposal id>:<version>`.
pub fn modal_view(card: &CardView, kind: SubmissionKind) -> serde_json::Value {
    todo!()
}

/// The button for an action id.
pub fn button_for(action_id: &str) -> Option<CardButton> {
    match action_id {
        APPROVE_ACTION => Some(CardButton::Approve),
        EDIT_ACTION => Some(CardButton::Edit),
        REJECT_ACTION => Some(CardButton::Reject),
        ANSWER_ACTION => Some(CardButton::Answer),
        _ => None,
    }
}

/// Parses `<proposal id>:<version>` from a button value or modal metadata.
pub fn parse_ref(value: &str) -> Option<(i64, u32)> {
    let (id, version) = value.split_once(':')?;
    Some((id.parse().ok()?, version.parse().ok()?))
}

/// Parses a `block_actions` payload into a tap.
pub fn parse_block_action(payload: &serde_json::Value) -> Result<CardAction, CardError> {
    todo!()
}

/// Parses a `view_submission` payload into a submission.
pub fn parse_view_submission(payload: &serde_json::Value) -> Result<CardSubmission, CardError> {
    todo!()
}

/// A short human label for an action kind, for headers and the audit log.
pub fn action_label(action: crate::model::ActionKind) -> &'static str {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_values_round_trip() {
        assert_eq!(parse_ref("12:3"), Some((12, 3)));
        assert_eq!(parse_ref("12"), None);
        assert_eq!(parse_ref("x:3"), None);
        assert_eq!(button_for(APPROVE_ACTION), Some(CardButton::Approve));
        assert_eq!(button_for("other"), None);
    }
}
