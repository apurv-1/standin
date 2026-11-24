//! Slack: Web API client, Socket Mode, intake, Block Kit cards, and the owner notifier.
//!
//! Owner: the Slack engineer (owns every file in `slack/`).
//! `SlackNotifier` here implements `traits::Notifier`. `web::SlackWeb` implements
//! `traits::SlackApi`. The other files are plain functions and types.
//!
//! Files:
//! - `web.rs`: the Web API over reqwest, with the bot, app and owner tokens.
//! - `socket.rs`: the Socket Mode websocket, envelope parsing, acks and reconnects.
//! - `intake.rs`: turning messages into events: owner verification, the mention filter, trust
//!   tiers, conversation keys, DM commands, and the `search.messages` sweep.
//! - `cards.rs`: Block Kit for cards and modals, and parsing taps and submissions.
//!
//! Text rules for everything posted, ported from v1 `src/approvals/blocks.ts` and
//! `src/executor.ts`: escape `&`, `<` and `>` in untrusted text so it cannot produce mentions or
//! links, never unfurl, and replace the em dash with a plain dash.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

pub mod cards;
pub mod intake;
pub mod socket;
pub mod web;

use std::rc::Rc;

use crate::model::{CardView, MessageRef, SubmissionKind};
use crate::traits::{LocalFuture, Notifier, NotifyError, SlackApi};

/// Posts cards and answers in the owner's DM with the bot.
pub struct SlackNotifier {
    api: Rc<dyn SlackApi>,
    /// The owner's DM channel with the bot, from `conversations.open` at startup.
    owner_dm: String,
}

impl SlackNotifier {
    pub fn new(api: Rc<dyn SlackApi>, owner_dm: String) -> SlackNotifier {
        SlackNotifier { api, owner_dm }
    }

    /// The DM channel cards go to.
    pub fn owner_dm(&self) -> &str {
        &self.owner_dm
    }
}

impl Notifier for SlackNotifier {
    fn show_card<'a>(
        &'a self,
        card: &'a CardView,
        existing: Option<&'a MessageRef>,
    ) -> LocalFuture<'a, Result<MessageRef, NotifyError>> {
        todo!()
    }

    fn open_modal<'a>(
        &'a self,
        trigger_id: &'a str,
        card: &'a CardView,
        kind: SubmissionKind,
    ) -> LocalFuture<'a, Result<(), NotifyError>> {
        todo!()
    }

    fn tell<'a>(
        &'a self,
        text: &'a str,
        thread_ts: Option<&'a str>,
    ) -> LocalFuture<'a, Result<MessageRef, NotifyError>> {
        todo!()
    }
}

/// Replaces every em dash with a plain dash. Applied to everything standin posts.
pub fn replace_em_dash(text: &str) -> String {
    text.replace('\u{2014}', "-")
}

/// Escapes `&`, `<` and `>`, so untrusted text cannot produce `<!channel>`, `<@U...>` or links.
pub fn escape_mrkdwn(text: &str) -> String {
    todo!()
}

/// Turns Slack's escaped text back into plain text: `&lt;` to `<` and so on. Used on text read from
/// Slack before it goes into prompts.
pub fn decode_slack_text(text: &str) -> String {
    todo!()
}

/// Compares Slack timestamps exactly, without floats, which cannot hold all 16 digits.
pub fn compare_ts(a: &str, b: &str) -> std::cmp::Ordering {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn em_dashes_become_plain_dashes() {
        assert_eq!(replace_em_dash("a \u{2014} b"), "a - b");
    }
}
