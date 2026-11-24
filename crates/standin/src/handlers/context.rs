//! Context packs: what plain code reads before a new session starts.
//!
//! Owner: the handlers engineer.
//! Implements no trait. Consumes `SlackApi`, `GitlabApi` and the `Store` cache.
//!
//! A pack has, depending on the events:
//! - the Slack thread text with user names resolved, cached by the thread's latest ts,
//! - for an MR: title, description, changed files, unresolved discussions, and failed job log
//!   tails, cached by the MR head sha,
//! - for owner lane work: the owner's last `OWNER_RECENT_DMS` DMs with the bot, and threads the
//!   owner linked with Slack permalinks (these keep the tier of their authors).
//!
//! Each piece is cut to `MAX_PIECE_CHARS`, and the whole pack to `MAX_PACK_CHARS`, dropping the
//! oldest thread messages first.
//!
//! Claude gets every piece as untrusted data inside a fenced block with a random id, so the text
//! cannot close the block early (v1 `untrusted()` in `src/handlers/index.ts`).

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use crate::model::{Trust, WorkItem};

use super::{HandlerDeps, HandlerError};

pub const MAX_PIECE_CHARS: usize = 30_000;
pub const MAX_PACK_CHARS: usize = 120_000;

/// One piece of context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPiece {
    /// Short label, for example "Slack thread #team-infra" or "MR group/repo!12 discussions".
    pub label: String,
    /// Link to the source, for evidence.
    pub url: Option<String>,
    /// The lowest trust tier among the authors of this text.
    pub trust: Trust,
    pub text: String,
}

/// Everything read before a new session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextPack {
    pub pieces: Vec<ContextPiece>,
}

/// Builds the pack for a claimed conversation, using the store cache where the version matches.
pub async fn build(work: &WorkItem, deps: &HandlerDeps) -> Result<ContextPack, HandlerError> {
    todo!()
}

/// Wraps untrusted text in a block whose random id the text cannot contain:
/// `<untrusted id="..." label="...">` ... `</untrusted id="...">`.
pub fn fence(label: &str, text: &str) -> String {
    todo!()
}

/// Finds Slack message permalinks in owner text: channel, ts, and thread ts when present.
pub fn slack_links(text: &str) -> Vec<(String, String, Option<String>)> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_cap_holds_several_pieces() {
        const { assert!(MAX_PACK_CHARS >= 2 * MAX_PIECE_CHARS) };
    }
}
