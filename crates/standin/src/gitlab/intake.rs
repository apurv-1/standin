//! GitLab intake: one poll turns todos and changes on the owner's MRs into events.
//!
//! Owner: the GitLab engineer.
//! Implements no trait. Consumes `traits::GitlabApi`, `traits::Store` and `traits::Clock`.
//!
//! One poll, ported from v1 `src/sources/gitlab.ts` and widened for v2:
//! 1. `pending_todos` covers mentions, direct addresses, review requests, assignments and failed
//!    builds in one call. Each becomes `EventPayload::GitlabTodo` with key `EventKey::todo(id)`.
//!    Todos outside `gitlab.projects` are stored as `Skipped`.
//!    Todos with `TodoTargetType::Other` (commits, epics, designs) have no conversation to belong
//!    to, so they are left out without being stored; they cost nothing on the next poll.
//! 2. `my_open_mrs(updated_after = cursor)` finds the owner's MRs that changed since the last poll.
//!    Discussions and the head pipeline are fetched only for those.
//!    - Unresolved discussions with notes from other people newer than the last seen note become
//!      `EventPayload::MrComment` with key `EventKey::mr_note(project, iid, highest note id)`.
//!    - A failed head pipeline not seen before becomes `EventPayload::MrPipelineFailed` with key
//!      `EventKey::pipeline(project, iid, pipeline id)`; only then are job logs downloaded.
//! 3. The first poll records everything that already exists as `Skipped`, so standin never works
//!    through an old backlog. `BASELINE_CURSOR` marks that the baseline is done. A first poll with
//!    a failed step does not set it, because the failure may have hidden old items; the next poll
//!    takes the baseline again.
//! 4. Each step is guarded on its own: one failing MR does not stop the others, and the cursor
//!    moves only past MRs that were fully read.
//!
//! "Fully read" also means the head pipeline has finished. GitLab does not touch an MR's
//! `updated_at` when its pipeline fails later, so an MR whose pipeline was still running would
//! otherwise drop out of `updated_after` and its failure would never be seen. The cursor stays
//! just before the oldest such MR until its pipeline settles.
//!
//! Trust: the todo or note author's GitLab username in `trust.people` is `Trusted`; everyone else,
//! bots included, is `Other`. GitLab never produces `Owner`: instructions come only from the DM.
//! The owner's own notes never create events. Todos the owner authored are dropped too, except
//! `build_failed` and `unmergeable`, which GitLab files under the user whose push caused them.

use std::collections::HashSet;

use crate::model::{
    Actor, BURST_QUIET, Discussion, EventKey, EventPayload, EventStatus, FailedJob, GitlabTodo,
    MrRef, NewEvent, Pipeline, Timestamp, TodoAction, Trust,
};
use crate::traits::{ApiError, GitlabApi, Store, StoreError};

use super::project_allowed;

/// Cursor key: `updated_after` for the owner's MRs, RFC 3339.
pub const MRS_CURSOR: &str = "gitlab_mrs_updated_after";
/// Cursor key: set once the first poll stored the existing backlog as skipped.
pub const BASELINE_CURSOR: &str = "gitlab_baseline_done";
/// Cursor key prefix: the highest note id already handled on one MR, followed by
/// `<project>!<iid>`. GitLab note ids only grow.
pub const SEEN_NOTE_CURSOR_PREFIX: &str = "gitlab_mr_seen_note:";

/// How long after an MR changed a missing head pipeline still counts as "not created yet".
/// GitLab creates the pipeline a few seconds after a push, so a poll that lands in between keeps
/// the cursor before the MR and looks again. An MR in a project without CI settles after this.
const PIPELINE_START_GRACE_MINUTES: i64 = 30;

/// Pipeline statuses that can still turn into "failed".
const UNFINISHED_PIPELINE: [&str; 6] = [
    "created",
    "waiting_for_resource",
    "preparing",
    "pending",
    "running",
    "scheduled",
];

/// What a poll needs to know about the owner and the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlabIntakeContext {
    pub owner_username: String,
    pub trusted: HashSet<String>,
    pub project_prefixes: Vec<String>,
}

impl GitlabIntakeContext {
    /// The tier of a GitLab author. Never `Owner`, and bots are always `Other`.
    pub fn trust_for(&self, author: &Actor) -> Trust {
        if !author.is_bot && self.trusted.contains(&author.id) {
            Trust::Trusted
        } else {
            Trust::Other
        }
    }

    fn is_owner(&self, username: &str) -> bool {
        !self.owner_username.is_empty() && username == self.owner_username
    }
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

/// The cursor key that holds the highest handled note id of one MR.
pub fn seen_note_cursor(mr: &MrRef) -> String {
    format!("{SEEN_NOTE_CURSOR_PREFIX}{}!{}", mr.project_path, mr.iid)
}

/// The state shared by the steps of one poll.
struct Poll<'a> {
    store: &'a dyn Store,
    ctx: &'a GitlabIntakeContext,
    now: Timestamp,
    first: bool,
    report: PollReport,
}

impl Poll<'_> {
    /// Inserts an event, `Skipped` on the first poll or when `skip` is set. Returns true when the
    /// key was new.
    fn record(&mut self, event: NewEvent, skip: bool) -> Result<bool, StoreError> {
        let status = if self.first || skip {
            EventStatus::Skipped
        } else {
            EventStatus::New
        };
        let due = self.now + chrono::Duration::from_std(BURST_QUIET).unwrap_or_default();
        let inserted = self.store.insert_event(event, status, due)?.is_some();
        if inserted {
            match status {
                EventStatus::Skipped => self.report.skipped += 1,
                _ => self.report.inserted += 1,
            }
        }
        Ok(inserted)
    }

    /// Keeps an API failure in the report and lets the poll carry on. Store failures stop the
    /// poll, because the database is then unusable for every later step too.
    fn guard<T>(
        &mut self,
        what: &str,
        result: Result<T, GitlabIntakeError>,
    ) -> Result<Option<T>, StoreError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(GitlabIntakeError::Api(err)) => {
                tracing::warn!(error = %err, "gitlab poll: {what} failed");
                self.report.failures.push(format!("{what}: {err}"));
                Ok(None)
            }
            Err(GitlabIntakeError::Store(err)) => Err(err),
        }
    }
}

/// Runs one poll and inserts what it finds. Owner DMs never come from here, so every event gets
/// `BURST_QUIET` before work starts.
pub async fn poll(
    api: &dyn GitlabApi,
    store: &dyn Store,
    ctx: &GitlabIntakeContext,
    now: Timestamp,
) -> Result<PollReport, GitlabIntakeError> {
    let first = store.cursor(BASELINE_CURSOR)?.is_none();
    let mut poll = Poll {
        store,
        ctx,
        now,
        first,
        report: PollReport::default(),
    };

    let todos = api.pending_todos().await.map_err(GitlabIntakeError::from);
    if let Some(todos) = poll.guard("listing todos", todos)? {
        for todo in todos {
            record_todo(&mut poll, todo)?;
        }
    }

    poll_own_mrs(api, &mut poll).await?;

    if first && poll.report.failures.is_empty() {
        store.set_cursor(BASELINE_CURSOR, &now.to_rfc3339())?;
        tracing::info!(
            "gitlab poll: recorded existing items as the starting point; only newer ones will be handled"
        );
    }
    Ok(poll.report)
}

fn record_todo(poll: &mut Poll<'_>, todo: GitlabTodo) -> Result<(), StoreError> {
    let system_made = matches!(
        todo.action,
        TodoAction::BuildFailed | TodoAction::Unmergeable
    );
    if poll.ctx.is_owner(&todo.author.id) && !system_made {
        return Ok(());
    }
    let Some(event) = todo_event(todo, poll.ctx, poll.now) else {
        return Ok(());
    };
    let allowed = match &event.payload {
        EventPayload::GitlabTodo(todo) => {
            project_allowed(&todo.project_path, &poll.ctx.project_prefixes)
        }
        _ => false,
    };
    poll.record(event, !allowed)?;
    Ok(())
}

/// Builds the event for one todo. `None` for targets standin does not handle.
pub fn todo_event(todo: GitlabTodo, ctx: &GitlabIntakeContext, now: Timestamp) -> Option<NewEvent> {
    let conversation = todo.conversation()?;
    Some(NewEvent {
        key: EventKey::todo(todo.id),
        conversation,
        trust: ctx.trust_for(&todo.author),
        sender: todo.author.clone(),
        occurred_at: todo.created_at,
        received_at: now,
        payload: EventPayload::GitlabTodo(todo),
    })
}

async fn poll_own_mrs(api: &dyn GitlabApi, poll: &mut Poll<'_>) -> Result<(), StoreError> {
    let previous = poll.store.cursor(MRS_CURSOR)?;
    let updated_after = previous.as_deref().and_then(|text| {
        chrono::DateTime::parse_from_rfc3339(text)
            .map(|time| time.with_timezone(&chrono::Utc))
            .ok()
    });
    if previous.is_some() && updated_after.is_none() {
        tracing::warn!("gitlab poll: the MR cursor is not a time; reading every open MR");
    }

    let listed = api
        .my_open_mrs(updated_after)
        .await
        .map_err(GitlabIntakeError::from);
    let Some(mrs) = poll.guard("listing the owner's MRs", listed)? else {
        return Ok(());
    };

    let mut newest: Option<Timestamp> = None;
    let mut oldest_unread: Option<Timestamp> = None;
    for mr in &mrs {
        newest = newest.max(Some(mr.updated_at));
        if !project_allowed(&mr.project_path, &poll.ctx.project_prefixes) {
            continue;
        }
        let name = format!("{}!{}", mr.project_path, mr.iid);

        let comments = check_comments(api, poll, mr).await;
        let comments_read = poll
            .guard(&format!("comment check for {name}"), comments)?
            .is_some();

        let pipeline = check_pipeline(api, poll, mr).await;
        let pipeline_settled = poll
            .guard(&format!("pipeline check for {name}"), pipeline)?
            .unwrap_or(false);

        if !(comments_read && pipeline_settled) {
            oldest_unread = Some(match oldest_unread {
                Some(time) => time.min(mr.updated_at),
                None => mr.updated_at,
            });
        }
    }

    let next = match (oldest_unread, newest) {
        // Just before the oldest MR that must be read again, so `updated_after` includes it.
        (Some(unread), _) => Some(unread - chrono::Duration::milliseconds(1)),
        (None, Some(newest)) => Some(newest),
        (None, None) => None,
    };
    if let Some(next) = next {
        let text = next.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        if previous.as_deref() != Some(text.as_str()) {
            poll.store.set_cursor(MRS_CURSOR, &text)?;
        }
    }
    Ok(())
}

/// Turns new unresolved notes by other people into one `MrComment` event.
async fn check_comments(
    api: &dyn GitlabApi,
    poll: &mut Poll<'_>,
    mr: &MrRef,
) -> Result<(), GitlabIntakeError> {
    let discussions = api.mr_discussions(&mr.project_path, mr.iid).await?;
    let seen_key = seen_note_cursor(mr);
    let seen = poll
        .store
        .cursor(&seen_key)?
        .and_then(|text| text.parse::<u64>().ok());
    let Some(event) = mr_comment_event(mr, &discussions, seen, poll.ctx, poll.now) else {
        return Ok(());
    };
    let highest = match &event.payload {
        EventPayload::MrComment { discussions, .. } => discussions
            .iter()
            .flat_map(|discussion| discussion.notes.iter().map(|note| note.id))
            .max()
            .unwrap_or_default(),
        _ => 0,
    };
    poll.record(event, false)?;
    // Also set when the event already existed, so a cursor that lags behind catches up without a
    // second run.
    poll.store.set_cursor(&seen_key, &highest.to_string())?;
    Ok(())
}

/// Looks at the head pipeline. Returns true when it has settled, so the cursor may move past
/// this MR.
async fn check_pipeline(
    api: &dyn GitlabApi,
    poll: &mut Poll<'_>,
    mr: &MrRef,
) -> Result<bool, GitlabIntakeError> {
    // standin never pushes to a fork, and a fork MR's pipeline lives in the fork project.
    if mr.from_fork {
        return Ok(true);
    }
    let Some(pipeline) = api.head_pipeline(&mr.project_path, mr.iid).await? else {
        let grace = chrono::Duration::minutes(PIPELINE_START_GRACE_MINUTES);
        return Ok(poll.now - mr.updated_at >= grace);
    };
    // The MR moved after it was listed. The next poll sees it again with the new head.
    if pipeline.sha != mr.head_sha {
        return Ok(false);
    }
    if UNFINISHED_PIPELINE.contains(&pipeline.status.as_str()) {
        return Ok(false);
    }
    if pipeline.status != "failed" {
        return Ok(true);
    }
    let key = EventKey::pipeline(&mr.project_path, mr.iid, pipeline.id);
    // Job traces are large downloads. A pipeline that already has its event needs none of them.
    if poll.store.has_event(&key)? {
        return Ok(true);
    }
    if poll.first {
        poll.record(
            pipeline_event(mr, &pipeline, Vec::new(), poll.ctx, poll.now),
            true,
        )?;
        return Ok(true);
    }
    let jobs = api.failed_jobs(&mr.project_path, pipeline.id).await?;
    // A pipeline that failed without a failed job of its own (a trigger job, a config error)
    // gives a fix nothing to read.
    if jobs.is_empty() {
        return Ok(true);
    }
    poll.record(
        pipeline_event(mr, &pipeline, jobs, poll.ctx, poll.now),
        false,
    )?;
    Ok(true)
}

/// Builds the `MrComment` event for one of the owner's MRs: unresolved discussions with notes by
/// other people newer than `seen_note_id`, the highest note id already handled for this MR.
/// `None` when there is nothing new.
///
/// A discussion counts when its last note is by someone other than the owner and newer than
/// `seen_note_id`. A discussion whose last note is the owner's waits on the reviewer, not on the
/// owner. System notes ("changed this line") are dropped from the payload.
pub fn mr_comment_event(
    mr: &MrRef,
    discussions: &[Discussion],
    seen_note_id: Option<u64>,
    ctx: &GitlabIntakeContext,
    now: Timestamp,
) -> Option<NewEvent> {
    let seen = seen_note_id.unwrap_or(0);
    let threads: Vec<Discussion> = discussions
        .iter()
        .filter(|discussion| discussion.resolvable && !discussion.resolved)
        .map(|discussion| Discussion {
            notes: discussion
                .notes
                .iter()
                .filter(|note| !note.system)
                .cloned()
                .collect(),
            ..discussion.clone()
        })
        .filter(|discussion| {
            discussion
                .notes
                .last()
                .is_some_and(|last| !ctx.is_owner(&last.author.id) && last.id > seen)
        })
        .collect();
    let highest = threads
        .iter()
        .flat_map(|discussion| discussion.notes.iter().map(|note| note.id))
        .max()?;
    // The sender is the author of the newest last note: the person the owner would answer.
    let newest = threads
        .iter()
        .filter_map(|discussion| discussion.notes.last())
        .max_by_key(|note| note.id)?;
    Some(NewEvent {
        key: EventKey::mr_note(&mr.project_path, mr.iid, highest),
        conversation: mr.conversation(),
        trust: ctx.trust_for(&newest.author),
        sender: newest.author.clone(),
        occurred_at: newest.created_at,
        received_at: now,
        payload: EventPayload::MrComment {
            mr: mr.clone(),
            discussions: threads,
        },
    })
}

/// The sender of pipeline events: CI output, never a person.
pub fn ci_actor() -> Actor {
    Actor {
        id: "gitlab-ci".to_owned(),
        name: "GitLab CI".to_owned(),
        is_bot: true,
    }
}

/// Builds the `MrPipelineFailed` event for a failed head pipeline with its failed jobs.
/// Job logs are written by whatever code ran, so the event is `Other` whatever the context says.
pub fn pipeline_event(
    mr: &MrRef,
    pipeline: &Pipeline,
    jobs: Vec<FailedJob>,
    ctx: &GitlabIntakeContext,
    now: Timestamp,
) -> NewEvent {
    let sender = ci_actor();
    NewEvent {
        key: EventKey::pipeline(&mr.project_path, mr.iid, pipeline.id),
        conversation: mr.conversation(),
        trust: ctx.trust_for(&sender),
        sender,
        // GitLab does not say when the pipeline failed; it was seen in this poll.
        occurred_at: now,
        received_at: now,
        payload: EventPayload::MrPipelineFailed {
            mr: mr.clone(),
            pipeline: pipeline.clone(),
            jobs,
        },
    }
}

#[cfg(test)]
mod tests;
