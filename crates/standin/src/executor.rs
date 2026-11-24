//! The executor: plain Rust, one function per action kind. It holds the write credentials.
//!
//! Owner: the policy and executor engineer.
//! Implements no trait. Consumes `traits::SlackApi` (owner posts), `traits::GitlabApi`,
//! `traits::Repos` (pushes), `traits::Store` (audit) and `traits::Clock`.
//!
//! Rules, ported from v1 `src/executor.ts`:
//! - Only proposals in `Approved` status run, and the daemon moved them there with
//!   `transition_proposal`, so a double tap runs once.
//! - Before acting, live state is re-read. The executor refuses with `ExecError::Stale` when the MR
//!   head moved, the MR is closed or retargeted, the branch moved, or someone already answered in
//!   the Slack thread after the proposal was made.
//! - Slack posts as the owner: text escaped with `slack::escape_mrkdwn`, unfurls off, `thread_ts`
//!   only when set.
//! - GitLab notes and MR descriptions: quick actions neutralized with `neutralize_quick_actions`,
//!   and the AI footer `AI_FOOTER` appended exactly once.
//! - Everything posted: em dash replaced with a plain dash. Empty text is refused.
//! - Pushes: never to a fork, never to the default branch, never forced; with a lease on the base
//!   sha. The worktree is removed afterwards, whatever happened.
//! - A todo is marked done after a note that answers it; failing to mark it does not fail the
//!   action.
//! - Every outcome, including refusals and stale state, is appended to the audit table.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::rc::Rc;

use crate::model::{Approver, Proposal};
use crate::traits::{ApiError, Clock, GitlabApi, RepoError, Repos, SlackApi, Store, StoreError};

/// The footer every GitLab comment standin posts ends with.
pub const AI_FOOTER: &str = "_[Drafted with AI assistant]_";

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// Live state changed since the proposal was made. Nothing was done.
    #[error("stale: {0}")]
    Stale(String),
    /// The proposal cannot run: wrong status, empty text, missing prepared change, a refused kind.
    #[error("refused: {0}")]
    Refused(String),
    /// GitLab is turned off but the action needs it.
    #[error("gitlab is not configured")]
    NoGitlab,
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Runs approved proposals.
pub struct Executor {
    pub slack: Rc<dyn SlackApi>,
    pub gitlab: Option<Rc<dyn GitlabApi>>,
    pub repos: Rc<dyn Repos>,
    pub store: Rc<dyn Store>,
    pub clock: Rc<dyn Clock>,
}

impl Executor {
    /// Performs one approved proposal, writes the audit entry, and returns a short result text.
    pub async fn execute(
        &self,
        proposal: &Proposal,
        approver: &Approver,
    ) -> Result<String, ExecError> {
        todo!()
    }

    /// Removes what a rejected, expired or failed proposal left on disk (its worktree).
    pub async fn discard(&self, proposal: &Proposal) -> Result<(), ExecError> {
        todo!()
    }
}

/// Escapes GitLab quick actions ("/merge", "/approve", "/assign @x") at the start of a line, so a
/// note posts words only. Markdown renders "\/" as a plain slash.
pub fn neutralize_quick_actions(body: &str) -> String {
    todo!()
}

/// Neutralizes quick actions, trims, and appends `AI_FOOTER` unless it is already the last line.
pub fn with_footer(body: &str) -> String {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_has_no_em_dash() {
        assert!(!AI_FOOTER.contains('\u{2014}'));
    }
}
