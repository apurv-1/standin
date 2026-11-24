//! Handlers: from a claimed conversation to stored proposals.
//!
//! Owner: the handlers engineer (owns `handlers/`).
//! Implements no trait. Consumes `Store`, `SlackApi`, `GitlabApi`, `Harness`, `ReadTable`,
//! `Repos` and `Clock`, and `policy::Policy`.
//!
//! One `handle` call:
//! 1. Pick the lane: `Owner` for owner DMs and promoted conversations, otherwise `Research`.
//! 2. Decide new session or resume: resume the conversation's session unless it is retired
//!    (`SessionRef::is_retired`) or from another lane. A resumed run gets only the new messages.
//! 3. For a new session, build the context pack (`context.rs`) and the full prompt
//!    (`prompts.rs`); for a resume, build the follow-up prompt.
//! 4. Set up the lane: owner lane gets a worktree (when the work names a repository) or an empty
//!    run directory; research lane gets an empty run directory, a run token from
//!    `ReadTable::open_run`, and an MCP config file.
//! 5. Run the harness. On `HarnessError::SessionGone`, retry once as a new session.
//! 6. Close the read ledger. A research lane run that returned any proposal other than `dm_owner`
//!    with zero bridge calls fails; it is never reported as "nothing found".
//! 7. Parse `RunOutput`, clean model text (em dash to "-", length caps), prepare commits for push
//!    and MR proposals with `Repos::commit_all`, and apply `Policy::decide` to each draft.
//! 8. Return the proposals and the updated session. The daemon stores them, posts the `dm_owner`
//!    answers, executes `auto` ones and draws cards for `ask` ones.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

pub mod context;
pub mod prompts;
#[cfg(test)]
pub(crate) mod testkit;

use std::rc::Rc;

use crate::config::{Config, Paths};
use crate::harness::tools::ConnectorAllowlist;
use crate::model::{NewProposal, RunRecord, SessionRef, WorkItem};
use crate::policy::Policy;
use crate::traits::{
    ApiError, Clock, GitlabApi, Harness, HarnessError, ReadTable, RepoError, Repos, SlackApi,
    Store, StoreError,
};

/// Length caps for model text, from v1.
pub const MAX_SLACK_TEXT: usize = 4000;
pub const MAX_GITLAB_TEXT: usize = 20000;
pub const MAX_SUMMARY: usize = 2000;

/// Everything a handler needs. Built once by the daemon.
pub struct HandlerDeps {
    pub config: Rc<Config>,
    pub paths: Rc<Paths>,
    pub store: Rc<dyn Store>,
    pub slack: Rc<dyn SlackApi>,
    /// `None` when GitLab is turned off.
    pub gitlab: Option<Rc<dyn GitlabApi>>,
    pub harness: Rc<dyn Harness>,
    pub reads: Rc<dyn ReadTable>,
    pub repos: Rc<dyn Repos>,
    pub clock: Rc<dyn Clock>,
    pub policy: Rc<Policy>,
    /// From `Harness::probe` at startup.
    pub allowlist: Rc<ConnectorAllowlist>,
    /// This binary, for the MCP config that starts `standin mcp-read`.
    pub exe: std::path::PathBuf,
}

/// The outcome of one handled conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Handled {
    /// What the run found, for the owner.
    pub summary: String,
    /// Proposals after policy, ready to store.
    pub proposals: Vec<NewProposal>,
    /// The session to store for the next message, or `None` to clear it.
    pub session: Option<SessionRef>,
    pub run: RunRecord,
}

#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    /// The run made no bridge calls when the work needed research.
    #[error("research run made no reads")]
    NoResearch { run: Box<RunRecord> },
    #[error(transparent)]
    Harness(#[from] HarnessError),
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error("model output: {0}")]
    Output(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl HandlerError {
    /// True when the same work may succeed on a later try without any change.
    pub fn is_transient(&self) -> bool {
        match self {
            HandlerError::Api(err) => err.is_transient(),
            HandlerError::Harness(HarnessError::Timeout(_) | HarnessError::Spawn(_)) => true,
            _ => false,
        }
    }
}

/// Handles one claimed conversation, per the module docs.
pub async fn handle(work: &WorkItem, deps: &HandlerDeps) -> Result<Handled, HandlerError> {
    todo!()
}

/// A follow-up in the same session after the owner typed a reply to a card or answered its
/// questions. Produces the next version of the card.
pub async fn follow_up(
    work: &WorkItem,
    owner_text: &str,
    deps: &HandlerDeps,
) -> Result<Handled, HandlerError> {
    todo!()
}

/// Replaces the em dash, trims, and cuts to `max` characters with "..." at the end.
pub fn clean_text(text: &str, max: usize) -> String {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_match_v1() {
        assert_eq!(MAX_SLACK_TEXT, 4000);
    }
}
