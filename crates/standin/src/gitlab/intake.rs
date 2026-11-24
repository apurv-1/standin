//! GitLab intake: one poll turns todos and changes on the owner's MRs into events.
//!
//! Owner: the GitLab engineer.
//! Implements no trait. Consumes `traits::GitlabApi`, `traits::Store` and `traits::Clock`.
//!
//! One poll, ported from v1 `src/sources/gitlab.ts` and widened for v2:
//! 1. `pending_todos` covers mentions, direct addresses, review requests, assignments and failed
//!    builds in one call. Each becomes `EventPayload::GitlabTodo` with key `EventKey::todo(id)`.
//!    Todos outside `gitlab.projects` or with `TodoTargetType::Other` are stored as `Skipped`.
//! 2. `my_open_mrs(updated_after = cursor)` finds the owner's MRs that changed since the last poll.
//!    Discussions and the head pipeline are fetched only for those.
//!    - Unresolved discussions with notes from other people newer than the last seen note become
//!      `EventPayload::MrComment` with key `EventKey::mr_note(project, iid, highest note id)`.
//!    - A failed head pipeline not seen before becomes `EventPayload::MrPipelineFailed` with key
//!      `EventKey::pipeline(project, iid, pipeline id)`; only then are job logs downloaded.
//! 3. The first poll records everything that already exists as `Skipped`, so standin never works
//!    through an old backlog. `BASELINE_CURSOR` marks that the baseline is done.
//! 4. Each step is guarded on its own: one failing MR does not stop the others, and the cursor
//!    moves only past MRs that were fully read.
//!
//! Trust: the todo or note author's GitLab username in `trust.people` is `Trusted`; everyone else,
//! bots included, is `Other`. GitLab never produces `Owner`: instructions come only from the DM.
//! The owner's own notes never create events.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::collections::HashSet;

use crate::model::{NewEvent, Timestamp};
use crate::traits::{ApiError, GitlabApi, Store, StoreError};

/// Cursor key: `updated_after` for the owner's MRs, RFC 3339.
pub const MRS_CURSOR: &str = "gitlab_mrs_updated_after";
/// Cursor key: set once the first poll stored the existing backlog as skipped.
pub const BASELINE_CURSOR: &str = "gitlab_baseline_done";

/// What a poll needs to know about the owner and the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlabIntakeContext {
    pub owner_username: String,
    pub trusted: HashSet<String>,
    pub project_prefixes: Vec<String>,
}

/// The outcome of one poll, for logs and `status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollReport {
    /// New events inserted as `New`.
    pub inserted: u32,
    /// Events inserted as `Skipped` (baseline, filtered projects, unknown targets).
    pub skipped: u32,
    /// Steps that failed, with their error text. The poll still counts as done.
    pub failures: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum GitlabIntakeError {
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Runs one poll and inserts what it finds. Owner DMs never come from here, so every event gets
/// `BURST_QUIET` before work starts.
pub async fn poll(
    api: &dyn GitlabApi,
    store: &dyn Store,
    ctx: &GitlabIntakeContext,
    now: Timestamp,
) -> Result<PollReport, GitlabIntakeError> {
    todo!()
}

/// Builds the `MrComment` event for one of the owner's MRs: unresolved discussions with notes by
/// other people newer than `seen_note_id`, the highest note id already handled for this MR.
/// `None` when there is nothing new.
pub fn mr_comment_event(
    mr: &crate::model::MrRef,
    discussions: &[crate::model::Discussion],
    seen_note_id: Option<u64>,
    ctx: &GitlabIntakeContext,
    now: Timestamp,
) -> Option<NewEvent> {
    todo!()
}

/// Builds the `MrPipelineFailed` event for a failed head pipeline with its failed jobs.
pub fn pipeline_event(
    mr: &crate::model::MrRef,
    pipeline: &crate::model::Pipeline,
    jobs: Vec<crate::model::FailedJob>,
    ctx: &GitlabIntakeContext,
    now: Timestamp,
) -> NewEvent {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_keys_are_distinct() {
        assert_ne!(MRS_CURSOR, BASELINE_CURSOR);
    }
}
