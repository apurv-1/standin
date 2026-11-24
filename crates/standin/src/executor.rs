//! The executor: plain Rust, one function per action kind. It holds the write credentials.
//!
//! Owner: the policy and executor engineer.
//! Implements no trait. Consumes `traits::SlackApi` (owner posts), `traits::GitlabApi`,
//! `traits::Repos` (pushes), `traits::Store` (audit) and `traits::Clock`.
//!
//! Rules, ported from v1 `src/executor.ts`:
//! - Only proposals in `Approved` status run, and the daemon moved them there with
//!   `transition_proposal`, so a double tap runs once. A proposal approved by policy must also
//!   have the `auto` decision, and a refused proposal never runs.
//! - Before acting, live state is re-read. The executor refuses with `ExecError::Stale` when the MR
//!   head moved, the MR is closed or retargeted, the branch moved, or someone already answered in
//!   the Slack thread or the GitLab discussion after the proposal was made.
//! - Slack posts as the owner: text escaped (`&`, `<`, `>`), unfurls off (the `SlackApi`
//!   implementation always sends that), `thread_ts` only when set.
//! - GitLab notes: quick actions neutralized with `neutralize_quick_actions`, and the AI footer
//!   `AI_FOOTER` appended exactly once. MR descriptions are neutralized too but get no footer,
//!   because a merge request body is not a comment.
//! - Everything posted: em dash replaced with a plain dash. Empty text is refused.
//! - Pushes: never to a fork, never to the default branch, never forced; with a lease on the base
//!   sha. The worktree is removed afterwards, whatever happened.
//! - A todo is marked done after a note that answers it; failing to mark it does not fail the
//!   action.
//! - Every outcome, including refusals and stale state, is appended to the audit table.
//!
//! The approval of an MR needs the head the review saw. `ProposalDraft` has no field for it, so the
//! handler records it in the store cache under `reviewed_head_key` and the executor reads it back.
//! Without that record an approval is refused.

use std::rc::Rc;

use uuid::Uuid;

pub use crate::gitlab::neutralize_quick_actions;
use crate::model::{
    ActionKind, ActionTarget, Approver, AuditEntry, AuditOutcome, ConversationKey, DmPost,
    EventPayload, MrRef, NoteTarget, Noteable, PolicyDecision, PreparedChange, Proposal,
    ProposalStatus, Timestamp,
};
use crate::policy::STANDIN_BRANCH_PREFIX;
use crate::slack::{compare_ts, escape_mrkdwn};
use crate::traits::{
    ApiError, Clock, GitlabApi, NewMergeRequest, OutgoingMessage, RepoError, Repos, SlackApi,
    SlackIdentity, Store, StoreError,
};

/// The footer every GitLab comment standin posts ends with.
pub const AI_FOOTER: &str = "_[Drafted with AI assistant]_";

/// Version tag for the reviewed head record in the store cache.
pub const REVIEWED_HEAD_VERSION: &str = "1";

/// How many messages of a Slack thread are read to see whether someone already answered.
const THREAD_CHECK_LIMIT: u32 = 200;
/// How many events of a conversation are read to find the todos a note answers.
const EVENT_LOOKBACK: usize = 200;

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
    /// Part of the action happened before a later step failed. The text says what is now live.
    #[error("partly done: {0}")]
    Partial(String),
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ExecError {
    fn outcome(&self) -> AuditOutcome {
        match self {
            ExecError::Stale(_) | ExecError::Repo(RepoError::RemoteMoved { .. }) => {
                AuditOutcome::Stale
            }
            ExecError::Refused(_) | ExecError::Repo(RepoError::Refused(_)) => AuditOutcome::Refused,
            _ => AuditOutcome::Failed,
        }
    }
}

/// The store cache key under which a handler records the head an approval was reviewed at.
/// The value is `"<head sha> <target branch>"`.
pub fn reviewed_head_key(run_id: Uuid, project: &str, iid: u64) -> String {
    format!("reviewed-head:{run_id}:{project}!{iid}")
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
        let result = self.run(proposal, approver).await;
        // The worktree of a prepared change is never needed again, whatever happened.
        if let Some(prepared) = &proposal.prepared
            && let Err(err) = self.repos.remove(&prepared.worktree).await
        {
            tracing::warn!(proposal = proposal.id, error = %err, "could not remove the worktree");
        }
        let (outcome, detail) = match &result {
            Ok(text) => (AuditOutcome::Executed, text.clone()),
            Err(err) => (err.outcome(), err.to_string()),
        };
        let entry = AuditEntry {
            at: self.clock.now(),
            proposal_id: Some(proposal.id),
            action: proposal.draft.action,
            target: describe_target(&proposal.draft.target),
            approver: approver.clone(),
            outcome,
            detail: plain(&detail),
        };
        if let Err(err) = self.store.append_audit(&entry) {
            // The action already happened or was refused; the error is all that can be reported.
            tracing::error!(proposal = proposal.id, error = %err, "could not write the audit entry");
        }
        result
    }

    /// Removes what a rejected, expired or failed proposal left on disk (its worktree).
    pub async fn discard(&self, proposal: &Proposal) -> Result<(), ExecError> {
        if let Some(prepared) = &proposal.prepared {
            self.repos.remove(&prepared.worktree).await?;
        }
        Ok(())
    }

    async fn run(&self, proposal: &Proposal, approver: &Approver) -> Result<String, ExecError> {
        if proposal.status != ProposalStatus::Approved {
            return Err(ExecError::Refused(format!(
                "the proposal is {:?}, not approved",
                proposal.status
            )));
        }
        match (proposal.decision, approver) {
            (PolicyDecision::Refuse, _) => {
                return Err(ExecError::Refused(format!(
                    "policy refused it: {}",
                    proposal.reason
                )));
            }
            (PolicyDecision::Ask, Approver::Policy) => {
                return Err(ExecError::Refused("it needs the owner's tap".into()));
            }
            _ => {}
        }
        match proposal.draft.action {
            ActionKind::DmOwner => self.dm_owner(proposal).await,
            ActionKind::SlackReply => self.slack_reply(proposal).await,
            ActionKind::SlackPost => self.slack_post(proposal).await,
            ActionKind::GitlabNote => self.gitlab_note(proposal).await,
            ActionKind::MrApprove => self.mr_approve(proposal).await,
            ActionKind::PushStandinBranch => self.push_standin_branch(proposal).await,
            ActionKind::PushReviewBranch => self.push_review_branch(proposal).await,
            ActionKind::MrOpen => self.mr_open(proposal).await,
            ActionKind::MrMerge
            | ActionKind::Delete
            | ActionKind::ForcePush
            | ActionKind::ChangeSettings => Err(ExecError::Refused(
                "standin never merges, deletes, force-pushes or changes settings".into(),
            )),
        }
    }

    fn gitlab(&self) -> Result<&dyn GitlabApi, ExecError> {
        self.gitlab.as_deref().ok_or(ExecError::NoGitlab)
    }

    // -----------------------------------------------------------------------------------------
    // Slack
    // -----------------------------------------------------------------------------------------

    async fn dm_owner(&self, proposal: &Proposal) -> Result<String, ExecError> {
        if proposal.draft.target != ActionTarget::OwnerDm {
            return Err(ExecError::Refused(
                "an answer to the owner must go to the owner's DM".into(),
            ));
        }
        let mut text = escape_mrkdwn(&require_text(proposal)?);
        // An answer with open questions goes out without a card, so the questions ride along.
        let questions: Vec<&str> = proposal
            .draft
            .questions
            .iter()
            .map(|q| q.trim())
            .filter(|q| !q.is_empty())
            .collect();
        if !questions.is_empty() {
            text.push_str("\n\n");
            for question in questions {
                text.push_str(&format!("- {}\n", escape_mrkdwn(question)));
            }
            text.truncate(text.trim_end().len());
        }
        let owner = self.slack.auth_test(SlackIdentity::Owner).await?;
        let channel = self.slack.open_dm(&owner.user_id).await?;
        let message = OutgoingMessage {
            channel,
            thread_ts: None,
            text,
            blocks: None,
        };
        let at = self
            .slack
            .post_message(SlackIdentity::Bot, &message)
            .await?;
        // An answer from a run that read only the owner's text may stay in the owner's DM
        // history word for word. Every other line of standin's there is shown as a reference.
        let owner_only = self
            .store
            .cached(
                &DmPost::owner_only_run_key(proposal.run_id),
                DmPost::VERSION,
            )
            .ok()
            .flatten()
            .is_some();
        if owner_only
            && let Err(err) = self.store.put_cached(
                &DmPost::key(&at.ts),
                DmPost::VERSION,
                &DmPost::OwnerAnswer.encode(),
            )
        {
            tracing::warn!(error = %err, "could not remember an answer in the owner's DM");
        }
        Ok("Answered in your DM".into())
    }

    async fn slack_reply(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let ActionTarget::Slack {
            channel,
            thread_ts: Some(thread_ts),
        } = &proposal.draft.target
        else {
            return Err(ExecError::Refused(
                "a Slack reply needs a channel and a thread".into(),
            ));
        };
        if !valid_channel(channel, false) || !valid_ts(thread_ts) {
            return Err(ExecError::Refused(
                "the Slack channel or thread id is malformed".into(),
            ));
        }
        let text = escape_mrkdwn(&require_text(proposal)?);
        self.check_thread_unanswered(proposal, channel, thread_ts)
            .await?;
        let message = OutgoingMessage {
            channel: channel.clone(),
            thread_ts: Some(thread_ts.clone()),
            text,
            blocks: None,
        };
        self.slack
            .post_message(SlackIdentity::Owner, &message)
            .await?;
        Ok("Replied in Slack".into())
    }

    async fn slack_post(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let ActionTarget::Slack {
            channel,
            thread_ts: None,
        } = &proposal.draft.target
        else {
            return Err(ExecError::Refused(
                "a new Slack message names a channel and no thread".into(),
            ));
        };
        if !valid_channel(channel, true) {
            return Err(ExecError::Refused(
                "the Slack channel id is malformed".into(),
            ));
        }
        let text = escape_mrkdwn(&require_text(proposal)?);
        // Without thread_ts Slack posts a new top-level message. No empty thread_ts is ever sent.
        let message = OutgoingMessage {
            channel: channel.clone(),
            thread_ts: None,
            text,
            blocks: None,
        };
        self.slack
            .post_message(SlackIdentity::Owner, &message)
            .await?;
        Ok("Posted in Slack".into())
    }

    /// Refuses when the owner, or someone other than the person who asked, wrote in the thread
    /// after the proposal was made. Bot messages do not count.
    async fn check_thread_unanswered(
        &self,
        proposal: &Proposal,
        channel: &str,
        thread_ts: &str,
    ) -> Result<(), ExecError> {
        let owner = self.slack.auth_test(SlackIdentity::Owner).await?;
        let since = slack_ts(proposal.created_at);
        let thread = self
            .slack
            .thread(channel, thread_ts, THREAD_CHECK_LIMIT)
            .await?;
        for message in thread {
            if compare_ts(&message.ts, &since) != std::cmp::Ordering::Greater
                || message.bot_id.is_some()
            {
                continue;
            }
            let Some(user) = message.user.as_deref() else {
                continue;
            };
            if user == owner.user_id {
                return Err(ExecError::Stale(
                    "you already wrote in the thread since the draft".into(),
                ));
            }
            if user != proposal.requested_by.id {
                return Err(ExecError::Stale(
                    "someone else wrote in the thread since the draft".into(),
                ));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // GitLab
    // -----------------------------------------------------------------------------------------

    async fn gitlab_note(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let gitlab = self.gitlab()?;
        let (project, iid, discussion_id, noteable) = match &proposal.draft.target {
            ActionTarget::GitlabMr {
                project,
                iid,
                discussion_id,
            } => (project, *iid, discussion_id, Noteable::MergeRequest),
            ActionTarget::GitlabIssue {
                project,
                iid,
                discussion_id,
            } => (project, *iid, discussion_id, Noteable::Issue),
            _ => {
                return Err(ExecError::Refused(
                    "a GitLab comment must target a merge request or an issue".into(),
                ));
            }
        };
        let body = with_footer(&require_text(proposal)?);
        if noteable == Noteable::MergeRequest {
            let fresh = gitlab.mr(project, iid).await?;
            if !fresh.open {
                return Err(ExecError::Stale(
                    "the merge request is no longer open".into(),
                ));
            }
            if let Some(id) = discussion_id {
                self.check_discussion_open(gitlab, proposal, project, iid, id)
                    .await?;
            }
        }
        let target = NoteTarget {
            project: project.clone(),
            noteable,
            iid,
        };
        let url = match discussion_id {
            Some(id) => gitlab.reply_to_discussion(&target, id, &body).await?,
            None => gitlab.create_note(&target, &body).await?,
        };
        self.mark_todos_done(gitlab, proposal, project, iid).await;
        Ok(match discussion_id {
            Some(_) => format!("Replied in the thread: {url}"),
            None => format!("Posted the comment: {url}"),
        })
    }

    async fn check_discussion_open(
        &self,
        gitlab: &dyn GitlabApi,
        proposal: &Proposal,
        project: &str,
        iid: u64,
        discussion_id: &str,
    ) -> Result<(), ExecError> {
        let me = gitlab.me().await?;
        let discussions = gitlab.mr_discussions(project, iid).await?;
        let Some(discussion) = discussions.iter().find(|d| d.id == discussion_id) else {
            return Err(ExecError::Stale("the discussion no longer exists".into()));
        };
        if discussion.resolved {
            return Err(ExecError::Stale(
                "the discussion was resolved since the draft".into(),
            ));
        }
        let answered = discussion
            .notes
            .iter()
            .any(|n| !n.system && n.created_at > proposal.created_at && n.author.id == me.username);
        if answered {
            return Err(ExecError::Stale(
                "you already replied in the discussion".into(),
            ));
        }
        Ok(())
    }

    /// Marks the todos this note answers as done. The note is already posted, so a failure here
    /// is logged and never fails the action.
    async fn mark_todos_done(
        &self,
        gitlab: &dyn GitlabApi,
        proposal: &Proposal,
        project: &str,
        iid: u64,
    ) {
        let events = match self
            .store
            .recent_events(&proposal.conversation, EVENT_LOOKBACK)
        {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(error = %err, "could not read events to mark todos done");
                return;
            }
        };
        let todos = events
            .iter()
            .filter(|e| proposal.event_ids.contains(&e.id))
            .filter_map(|e| match &e.payload {
                EventPayload::GitlabTodo(todo)
                    if todo.iid == iid
                        && (todo.project_path == project
                            || todo.project_id.to_string() == project) =>
                {
                    Some(todo.id)
                }
                _ => None,
            });
        for id in todos {
            if let Err(err) = gitlab.mark_todo_done(id).await {
                tracing::warn!(todo = id, error = %err, "could not mark the todo done");
            }
        }
    }

    async fn mr_approve(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let gitlab = self.gitlab()?;
        let ActionTarget::GitlabMr { project, iid, .. } = &proposal.draft.target else {
            return Err(ExecError::Refused(
                "an approval must target a merge request".into(),
            ));
        };
        let key = reviewed_head_key(proposal.run_id, project, *iid);
        let Some(record) = self.store.cached(&key, REVIEWED_HEAD_VERSION)? else {
            return Err(ExecError::Refused(
                "the head the review saw is unknown, so nothing can be approved".into(),
            ));
        };
        let (sha, target_branch) = record.split_once(' ').unwrap_or((record.as_str(), ""));
        let fresh = gitlab.mr(project, *iid).await?;
        if !fresh.open {
            return Err(ExecError::Stale(
                "the merge request is no longer open".into(),
            ));
        }
        if fresh.head_sha != sha {
            return Err(ExecError::Stale("new commits since the review".into()));
        }
        // A retarget keeps the head sha but changes what the approval covers.
        if !target_branch.is_empty() && fresh.target_branch != target_branch {
            return Err(ExecError::Stale(
                "the target branch changed since the review".into(),
            ));
        }
        gitlab.approve_mr(project, *iid, sha).await?;
        Ok(format!("Approved !{} at {}", fresh.iid, short(sha)))
    }

    // -----------------------------------------------------------------------------------------
    // Pushes and merge requests
    // -----------------------------------------------------------------------------------------

    fn prepared<'p>(&self, proposal: &'p Proposal) -> Result<&'p PreparedChange, ExecError> {
        let prepared = proposal
            .prepared
            .as_ref()
            .ok_or_else(|| ExecError::Refused("no commit was prepared".into()))?;
        let ActionTarget::GitlabBranch { project, branch } = &proposal.draft.target else {
            return Err(ExecError::Refused("a push must target a branch".into()));
        };
        if &prepared.branch != branch || &prepared.project.path != project {
            return Err(ExecError::Refused(
                "the prepared commit is for another project or branch".into(),
            ));
        }
        if prepared.branch == prepared.project.default_branch {
            return Err(ExecError::Refused(
                "standin never pushes to the default branch".into(),
            ));
        }
        Ok(prepared)
    }

    async fn push_standin_branch(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let gitlab = self.gitlab()?;
        let prepared = self.prepared(proposal)?;
        if !prepared.branch.starts_with(STANDIN_BRANCH_PREFIX) {
            return Err(ExecError::Refused(format!(
                "only branches under {STANDIN_BRANCH_PREFIX} are pushed this way"
            )));
        }
        if prepared.base_sha.is_none()
            && gitlab
                .branch_exists(&prepared.project.path, &prepared.branch)
                .await?
        {
            return Err(ExecError::Stale(format!(
                "the branch {} appeared since the change was prepared",
                prepared.branch
            )));
        }
        self.push(prepared).await
    }

    async fn push_review_branch(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let gitlab = self.gitlab()?;
        let prepared = self.prepared(proposal)?;
        let Some(base_sha) = &prepared.base_sha else {
            return Err(ExecError::Refused(
                "a push to a reviewed branch must build on its current head".into(),
            ));
        };
        if let ConversationKey::MergeRequest { project, iid } = &proposal.conversation {
            let fresh = gitlab.mr(project, *iid).await?;
            check_mr_branch(&fresh, prepared, base_sha)?;
        }
        self.push(prepared).await
    }

    async fn push(&self, prepared: &PreparedChange) -> Result<String, ExecError> {
        match self.repos.push(prepared).await {
            Ok(()) => Ok(format!(
                "Pushed {} to {}",
                short(&prepared.commit_sha),
                prepared.branch
            )),
            Err(RepoError::RemoteMoved { expected, found }) => Err(ExecError::Stale(format!(
                "the branch moved from {} to {} since the change was prepared",
                short(&expected),
                short(&found)
            ))),
            Err(err) => Err(err.into()),
        }
    }

    async fn mr_open(&self, proposal: &Proposal) -> Result<String, ExecError> {
        let gitlab = self.gitlab()?;
        let ActionTarget::GitlabBranch { project, branch } = &proposal.draft.target else {
            return Err(ExecError::Refused(
                "a merge request must target its source branch".into(),
            ));
        };
        let Some(change) = &proposal.draft.change else {
            return Err(ExecError::Refused(
                "the proposal has no merge request text".into(),
            ));
        };
        let title = plain(change.mr_title.as_deref().unwrap_or(""))
            .trim()
            .to_owned();
        if title.is_empty() {
            return Err(ExecError::Refused("a merge request needs a title".into()));
        }
        if change.branch != *branch || change.project != *project || change.base_branch == *branch {
            return Err(ExecError::Refused(
                "the merge request branches do not match".into(),
            ));
        }
        let pushed = match &proposal.prepared {
            Some(_) => {
                let prepared = self.prepared(proposal)?;
                if prepared.base_sha.is_some() {
                    return Err(ExecError::Refused(
                        "a new merge request pushes a new branch only".into(),
                    ));
                }
                if gitlab.branch_exists(project, branch).await? {
                    return Err(ExecError::Stale(format!(
                        "the branch {branch} appeared since the change was prepared"
                    )));
                }
                self.push(prepared).await?;
                true
            }
            None => {
                if !gitlab.branch_exists(project, branch).await? {
                    return Err(ExecError::Stale(format!(
                        "the branch {branch} does not exist"
                    )));
                }
                false
            }
        };
        let request = NewMergeRequest {
            source_branch: branch.clone(),
            target_branch: change.base_branch.clone(),
            title,
            description: neutralize_quick_actions(&plain(
                change.mr_description.as_deref().unwrap_or(""),
            ))
            .trim()
            .to_owned(),
        };
        match gitlab.create_mr(project, &request).await {
            Ok(url) => Ok(format!("Opened {url}")),
            // The owner has to know that a branch now exists on GitLab without a merge request.
            Err(err) if pushed => Err(ExecError::Partial(format!(
                "pushed {branch} but could not open the merge request: {err}"
            ))),
            Err(err) => Err(err.into()),
        }
    }
}

fn check_mr_branch(
    fresh: &MrRef,
    prepared: &PreparedChange,
    base_sha: &str,
) -> Result<(), ExecError> {
    if fresh.from_fork {
        return Err(ExecError::Refused(
            "the source branch lives in a fork; standin never pushes to forks".into(),
        ));
    }
    if fresh.source_branch != prepared.branch {
        return Err(ExecError::Refused(
            "the branch is not the source branch of this merge request".into(),
        ));
    }
    if !fresh.open {
        return Err(ExecError::Stale(
            "the merge request is no longer open".into(),
        ));
    }
    if fresh.head_sha != base_sha {
        return Err(ExecError::Stale(
            "the branch moved since the change was prepared".into(),
        ));
    }
    Ok(())
}

/// The proposal's text with the em dash replaced, trimmed, and refused when empty. The owner can
/// edit the text in Slack, so an empty body can reach this point.
fn require_text(proposal: &Proposal) -> Result<String, ExecError> {
    let text = plain(proposal.draft.text.as_deref().unwrap_or(""));
    let text = text.trim();
    if text.is_empty() {
        return Err(ExecError::Refused(
            "refusing to post an empty message".into(),
        ));
    }
    Ok(text.to_owned())
}

fn plain(text: &str) -> String {
    text.replace('\u{2014}', "-")
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// Where an action goes, in words, for the audit log.
pub fn describe_target(target: &ActionTarget) -> String {
    match target {
        ActionTarget::OwnerDm => "the owner's DM".into(),
        ActionTarget::Slack {
            channel,
            thread_ts: Some(ts),
        } => format!("Slack {channel} thread {ts}"),
        ActionTarget::Slack { channel, .. } => format!("Slack {channel}"),
        ActionTarget::GitlabMr {
            project,
            iid,
            discussion_id,
        } => match discussion_id {
            Some(id) => format!("MR {project}!{iid} discussion {id}"),
            None => format!("MR {project}!{iid}"),
        },
        ActionTarget::GitlabIssue {
            project,
            iid,
            discussion_id,
        } => match discussion_id {
            Some(id) => format!("issue {project}#{iid} discussion {id}"),
            None => format!("issue {project}#{iid}"),
        },
        ActionTarget::GitlabBranch { project, branch } => format!("branch {branch} of {project}"),
    }
}

/// A Slack channel id: C, D or G followed by capitals and digits. A user id (U or W) is accepted
/// only for a new message, which Slack delivers as a DM.
fn valid_channel(channel: &str, allow_user: bool) -> bool {
    let mut chars = channel.chars();
    let first_ok = match chars.next() {
        Some('C' | 'D' | 'G') => true,
        Some('U' | 'W') => allow_user,
        _ => false,
    };
    first_ok && channel.len() > 1 && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// A Slack timestamp: digits, a dot, digits.
fn valid_ts(ts: &str) -> bool {
    ts.split_once('.').is_some_and(|(a, b)| {
        !a.is_empty() && !b.is_empty() && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
    })
}

/// The Slack timestamp of a point in time, for comparing with message ts.
fn slack_ts(at: Timestamp) -> String {
    format!("{}.{:06}", at.timestamp(), at.timestamp_subsec_micros())
}

/// Neutralizes quick actions, trims, and appends `AI_FOOTER` unless it is already the last line.
pub fn with_footer(body: &str) -> String {
    let text = neutralize_quick_actions(&plain(body));
    let text = text.trim();
    if text.ends_with(AI_FOOTER) {
        text.to_owned()
    } else if text.is_empty() {
        AI_FOOTER.to_owned()
    } else {
        format!("{text}\n\n{AI_FOOTER}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::handlers::testkit::*;
    use crate::model::*;
    use crate::traits::ManualClock;

    #[test]
    fn footer_has_no_em_dash() {
        assert!(!AI_FOOTER.contains('\u{2014}'));
    }

    struct Rig {
        slack: Rc<FakeSlack>,
        gitlab: Rc<FakeGitlab>,
        repos: Rc<FakeRepos>,
        store: Rc<FakeStore>,
        exec: Executor,
    }

    fn rig(gitlab: FakeGitlab) -> Rig {
        let slack = Rc::new(FakeSlack::default());
        let gitlab = Rc::new(gitlab);
        let repos = Rc::new(FakeRepos::default());
        let store = Rc::new(FakeStore::default());
        let exec = Executor {
            slack: slack.clone(),
            gitlab: Some(gitlab.clone()),
            repos: repos.clone(),
            store: store.clone(),
            clock: Rc::new(ManualClock::new(t0() + chrono::Duration::hours(1))),
        };
        Rig {
            slack,
            gitlab,
            repos,
            store,
            exec,
        }
    }

    fn proposal(action: ActionKind, target: ActionTarget, text: Option<&str>) -> Proposal {
        Proposal {
            id: 5,
            conversation: ConversationKey::MergeRequest {
                project: "g/r".into(),
                iid: 3,
            },
            run_id: Uuid::nil(),
            event_ids: vec![1],
            lane: Lane::Owner,
            requested_by: actor("UASKER"),
            trust: Trust::Other,
            draft: ProposalDraft {
                action,
                target,
                text: text.map(str::to_owned),
                change: None,
                confidence: 0.9,
                questions: vec![],
                evidence: vec![],
                ask_owner: false,
            },
            prepared: None,
            decision: PolicyDecision::Ask,
            reason: "policy asks for your tap".into(),
            version: 1,
            status: ProposalStatus::Approved,
            result: None,
            created_at: t0(),
            expires_at: t0() + chrono::Duration::hours(24),
        }
    }

    fn tap() -> Approver {
        Approver::OwnerTap {
            user_id: "UOWNER".into(),
        }
    }

    fn mr_target(discussion: Option<&str>) -> ActionTarget {
        ActionTarget::GitlabMr {
            project: "g/r".into(),
            iid: 3,
            discussion_id: discussion.map(str::to_owned),
        }
    }

    fn prepared(branch: &str, base: Option<&str>) -> PreparedChange {
        PreparedChange {
            project: project_info("g/r"),
            worktree: PathBuf::from("/state/worktrees/w9"),
            branch: branch.into(),
            base_branch: "main".into(),
            commit_sha: "c0ffee1234567890".into(),
            base_sha: base.map(str::to_owned),
            commit_message: "fix: thing".into(),
            diff_stat: "1 file changed".into(),
            files: vec!["src/a.rs".into()],
        }
    }

    fn branch_target(branch: &str) -> ActionTarget {
        ActionTarget::GitlabBranch {
            project: "g/r".into(),
            branch: branch.into(),
        }
    }

    fn last_audit(r: &Rig) -> AuditEntry {
        r.store
            .audit
            .borrow()
            .last()
            .cloned()
            .expect("an audit entry")
    }

    #[test]
    fn quick_actions_are_neutralized_only_at_line_start() {
        let body = "/merge\n  /approve now\n\t/assign @x\n/close\r\nsee /merge here\n/usr/bin/env\n// note\n/ alone\n/x.y";
        let out = neutralize_quick_actions(body);
        assert_eq!(
            out,
            "\\/merge\n  \\/approve now\n\t\\/assign @x\n\\/close\nsee /merge here\n/usr/bin/env\n// note\n/ alone\n/x.y"
        );
        assert_eq!(neutralize_quick_actions("/MERGE"), "\\/MERGE");
        assert_eq!(neutralize_quick_actions(""), "");
    }

    #[test]
    fn footer_is_added_exactly_once() {
        assert_eq!(
            with_footer("hi \u{2014} there\n"),
            format!("hi - there\n\n{AI_FOOTER}")
        );
        let once = with_footer("hi");
        assert_eq!(with_footer(&once), once);
        assert_eq!(with_footer(&format!("{once}\n\n")), once);
        assert!(with_footer("/merge please").starts_with("\\/merge"));
    }

    #[test]
    fn slack_helpers_hold() {
        assert_eq!(
            escape_mrkdwn("<!channel> & <@U1|x>"),
            "&lt;!channel&gt; &amp; &lt;@U1|x&gt;"
        );
        assert_eq!(
            compare_ts("1700000000.000200", "1700000000.0002"),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            compare_ts("999999999.9", "1000000000.0"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_ts("1700000000.000201", "1700000000.000200"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(slack_ts(t0()), "1772359200.000000");
        assert!(valid_channel("C0123", false));
        assert!(!valid_channel("U0123", false));
        assert!(valid_channel("U0123", true));
        assert!(!valid_channel("C", true));
        assert!(!valid_channel("c123", true));
        assert!(!valid_channel("C12;3", true));
        assert!(valid_ts("1.2") && !valid_ts("1.") && !valid_ts("x.1") && !valid_ts("12"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slack_reply_escapes_and_posts_as_the_owner_in_the_thread() {
        let r = rig(FakeGitlab::default());
        r.slack.set_thread(
            "C1",
            "1772350000.000100",
            vec![
                slack_message("C1", "1772350000.000100", None, "UASKER", "q?"),
                // The asker's own follow-up after the draft does not make it stale.
                slack_message(
                    "C1",
                    "1772359300.000000",
                    Some("1772350000.000100"),
                    "UASKER",
                    "bump",
                ),
            ],
        );
        let p = proposal(
            ActionKind::SlackReply,
            ActionTarget::Slack {
                channel: "C1".into(),
                thread_ts: Some("1772350000.000100".into()),
            },
            Some("ping <!channel> \u{2014} done"),
        );
        let out = r.exec.execute(&p, &tap()).await.unwrap();
        assert_eq!(out, "Replied in Slack");
        let posts = r.slack.posts.borrow();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, SlackIdentity::Owner);
        assert_eq!(posts[0].1.text, "ping &lt;!channel&gt; - done");
        assert_eq!(posts[0].1.thread_ts.as_deref(), Some("1772350000.000100"));
        assert_eq!(last_audit(&r).outcome, AuditOutcome::Executed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slack_reply_is_stale_when_someone_answered() {
        for user in ["UOWNER", "UOTHER"] {
            let r = rig(FakeGitlab::default());
            let late = slack_message("C1", "1772359300.000000", Some("1.1"), user, "answered");
            r.slack.set_thread("C1", "1.1", vec![late]);
            let p = proposal(
                ActionKind::SlackReply,
                ActionTarget::Slack {
                    channel: "C1".into(),
                    thread_ts: Some("1.1".into()),
                },
                Some("hi"),
            );
            let err = r.exec.execute(&p, &tap()).await.unwrap_err();
            assert!(matches!(err, ExecError::Stale(_)), "{user}: {err}");
            assert!(r.slack.posts.borrow().is_empty());
            assert_eq!(last_audit(&r).outcome, AuditOutcome::Stale);
        }
        // A bot message after the draft does not count.
        let r = rig(FakeGitlab::default());
        let mut bot = slack_message("C1", "1772359300.000000", Some("1.1"), "UOTHER", "beep");
        bot.bot_id = Some("B1".into());
        r.slack.set_thread("C1", "1.1", vec![bot]);
        let p = proposal(
            ActionKind::SlackReply,
            ActionTarget::Slack {
                channel: "C1".into(),
                thread_ts: Some("1.1".into()),
            },
            Some("hi"),
        );
        r.exec.execute(&p, &tap()).await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_dm_answer_carries_its_open_questions() {
        let r = rig(FakeGitlab::default());
        let mut dm = proposal(ActionKind::DmOwner, ActionTarget::OwnerDm, Some("Here."));
        dm.decision = PolicyDecision::Auto;
        dm.draft.questions = vec!["which repo?".into(), "  ".into()];
        r.exec.execute(&dm, &Approver::Policy).await.unwrap();
        assert_eq!(r.slack.posts.borrow()[0].1.text, "Here.\n\n- which repo?");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slack_post_has_no_thread_and_dm_owner_uses_the_bot() {
        let r = rig(FakeGitlab::default());
        let p = proposal(
            ActionKind::SlackPost,
            ActionTarget::Slack {
                channel: "C9".into(),
                thread_ts: None,
            },
            Some("hello"),
        );
        assert_eq!(r.exec.execute(&p, &tap()).await.unwrap(), "Posted in Slack");
        let mut dm = proposal(ActionKind::DmOwner, ActionTarget::OwnerDm, Some("done"));
        dm.decision = PolicyDecision::Auto;
        assert_eq!(
            r.exec.execute(&dm, &Approver::Policy).await.unwrap(),
            "Answered in your DM"
        );
        let posts = r.slack.posts.borrow();
        assert_eq!(posts[0].1.thread_ts, None);
        assert_eq!(posts[0].0, SlackIdentity::Owner);
        assert_eq!(posts[1].0, SlackIdentity::Bot);
        assert_eq!(posts[1].1.channel, "DBOT");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_answers_of_owner_only_runs_are_remembered_word_for_word() {
        let r = rig(FakeGitlab::default());
        let mut dm = proposal(ActionKind::DmOwner, ActionTarget::OwnerDm, Some("done"));
        dm.decision = PolicyDecision::Auto;
        let remembered = |r: &Rig| {
            r.store
                .cached(&DmPost::key("1772359200.000900"), DmPost::VERSION)
                .unwrap()
        };
        // A run that read other people's text: its answer stays a reference in the history.
        r.exec.execute(&dm, &Approver::Policy).await.unwrap();
        assert_eq!(remembered(&r), None);

        r.store
            .put_cached(&DmPost::owner_only_run_key(dm.run_id), DmPost::VERSION, "1")
            .unwrap();
        r.exec.execute(&dm, &Approver::Policy).await.unwrap();
        assert_eq!(remembered(&r), Some(DmPost::OwnerAnswer.encode()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn empty_and_malformed_slack_proposals_are_refused() {
        let r = rig(FakeGitlab::default());
        for text in [None, Some(""), Some("  \n")] {
            let p = proposal(
                ActionKind::SlackPost,
                ActionTarget::Slack {
                    channel: "C9".into(),
                    thread_ts: None,
                },
                text,
            );
            assert!(matches!(
                r.exec.execute(&p, &tap()).await,
                Err(ExecError::Refused(_))
            ));
        }
        let bad_channel = proposal(
            ActionKind::SlackReply,
            ActionTarget::Slack {
                channel: "<!here>".into(),
                thread_ts: Some("1.1".into()),
            },
            Some("hi"),
        );
        assert!(matches!(
            r.exec.execute(&bad_channel, &tap()).await,
            Err(ExecError::Refused(_))
        ));
        assert!(r.slack.posts.borrow().is_empty());
        assert_eq!(r.store.audit.borrow().len(), 4);
        assert!(
            r.store
                .audit
                .borrow()
                .iter()
                .all(|a| a.outcome == AuditOutcome::Refused)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_and_decision_gate_execution() {
        let r = rig(FakeGitlab::default());
        let mut pending = proposal(ActionKind::DmOwner, ActionTarget::OwnerDm, Some("x"));
        pending.status = ProposalStatus::Pending;
        assert!(matches!(
            r.exec.execute(&pending, &tap()).await,
            Err(ExecError::Refused(_))
        ));

        let mut refused = proposal(ActionKind::DmOwner, ActionTarget::OwnerDm, Some("x"));
        refused.decision = PolicyDecision::Refuse;
        assert!(matches!(
            r.exec.execute(&refused, &tap()).await,
            Err(ExecError::Refused(_))
        ));

        // Policy cannot approve something that needs a tap.
        let ask = proposal(ActionKind::DmOwner, ActionTarget::OwnerDm, Some("x"));
        assert!(matches!(
            r.exec.execute(&ask, &Approver::Policy).await,
            Err(ExecError::Refused(_))
        ));

        for action in [
            ActionKind::MrMerge,
            ActionKind::Delete,
            ActionKind::ForcePush,
            ActionKind::ChangeSettings,
        ] {
            let p = proposal(action, mr_target(None), None);
            assert!(matches!(
                r.exec.execute(&p, &tap()).await,
                Err(ExecError::Refused(_))
            ));
        }
        assert!(r.slack.posts.borrow().is_empty());
        assert!(r.gitlab.log().is_empty());
        assert_eq!(r.store.audit.borrow().len(), 7);
        let entry = last_audit(&r);
        assert_eq!(entry.proposal_id, Some(5));
        assert_eq!(entry.approver, tap());
        assert_eq!(entry.target, "MR g/r!3");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gitlab_note_neutralizes_adds_footer_and_marks_the_todo() {
        let gitlab = FakeGitlab::with_mr(mr_ref("g/r", 3, "head1"));
        gitlab.fail_mark_todo.set(true);
        let r = rig(gitlab);
        r.store.events.borrow_mut().push(Event {
            id: 1,
            key: EventKey::todo(44),
            conversation: ConversationKey::MergeRequest {
                project: "g/r".into(),
                iid: 3,
            },
            trust: Trust::Other,
            sender: actor("alice"),
            payload: EventPayload::GitlabTodo(GitlabTodo {
                id: 44,
                action: TodoAction::Mentioned,
                target_type: TodoTargetType::MergeRequest,
                project_id: 7,
                project_path: "g/r".into(),
                iid: 3,
                target_title: "t".into(),
                target_url: "u".into(),
                author: actor("alice"),
                body: "@owner?".into(),
                created_at: t0(),
            }),
            occurred_at: t0(),
            received_at: t0(),
            status: EventStatus::Processing,
            attempts: 0,
            error: None,
        });
        let p = proposal(
            ActionKind::GitlabNote,
            mr_target(None),
            Some("/approve\nlooks good"),
        );
        let out = r.exec.execute(&p, &tap()).await.unwrap();
        assert!(out.starts_with("Posted the comment"), "{out}");
        let log = r.gitlab.log();
        assert!(
            log.contains(&format!(
                "create_note MergeRequest g/r3 \\/approve\nlooks good\n\n{AI_FOOTER}"
            )),
            "{log:?}"
        );
        // The todo could not be marked done, and the action still succeeded.
        assert!(log.contains(&"mark_todo_done 44".to_owned()));
        assert_eq!(last_audit(&r).outcome, AuditOutcome::Executed);
    }

    fn discussion(resolved: bool, late_note_by: Option<&str>) -> Discussion {
        let mut notes = vec![Note {
            id: 1,
            author: actor("alice"),
            body: "why?".into(),
            file: None,
            line: None,
            system: false,
            created_at: t0() - chrono::Duration::hours(1),
        }];
        if let Some(author) = late_note_by {
            notes.push(Note {
                id: 2,
                author: actor(author),
                body: "done".into(),
                file: None,
                line: None,
                system: false,
                created_at: t0() + chrono::Duration::minutes(5),
            });
        }
        Discussion {
            id: "d1".into(),
            resolvable: true,
            resolved,
            notes,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discussion_replies_check_live_state() {
        let cases = [
            (Some(discussion(false, None)), true),
            (Some(discussion(false, Some("alice"))), true),
            (Some(discussion(true, None)), false),
            (Some(discussion(false, Some("owner"))), false),
            (None, false),
        ];
        for (found, ok) in cases {
            let gitlab = FakeGitlab::with_mr(mr_ref("g/r", 3, "head1"));
            gitlab
                .discussions
                .borrow_mut()
                .insert(("g/r".into(), 3), found.into_iter().collect());
            let r = rig(gitlab);
            let p = proposal(ActionKind::GitlabNote, mr_target(Some("d1")), Some("fixed"));
            let result = r.exec.execute(&p, &tap()).await;
            assert_eq!(result.is_ok(), ok, "{result:?}");
            let replied = r
                .gitlab
                .log()
                .iter()
                .any(|l| l.starts_with("reply g/r3 d1"));
            assert_eq!(replied, ok);
            if !ok {
                assert!(matches!(result, Err(ExecError::Stale(_))));
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notes_on_closed_mrs_are_stale_and_gitlab_may_be_off() {
        let mut mr = mr_ref("g/r", 3, "head1");
        mr.open = false;
        let r = rig(FakeGitlab::with_mr(mr));
        let p = proposal(ActionKind::GitlabNote, mr_target(None), Some("hi"));
        assert!(matches!(
            r.exec.execute(&p, &tap()).await,
            Err(ExecError::Stale(_))
        ));

        let mut off = rig(FakeGitlab::default());
        off.exec.gitlab = None;
        let err = off.exec.execute(&p, &tap()).await.unwrap_err();
        assert!(matches!(err, ExecError::NoGitlab));
        assert_eq!(last_audit(&off).outcome, AuditOutcome::Failed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn issue_notes_post_without_mr_checks() {
        let r = rig(FakeGitlab::default());
        let p = proposal(
            ActionKind::GitlabNote,
            ActionTarget::GitlabIssue {
                project: "g/r".into(),
                iid: 8,
                discussion_id: None,
            },
            Some("on it"),
        );
        r.exec.execute(&p, &tap()).await.unwrap();
        assert_eq!(r.gitlab.log().len(), 1);
        assert!(r.gitlab.log()[0].starts_with("create_note Issue g/r8 on it"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notes_cannot_hide_a_quick_action_behind_a_form_feed() {
        let r = rig(FakeGitlab::default());
        let p = proposal(
            ActionKind::GitlabNote,
            ActionTarget::GitlabIssue {
                project: "g/r".into(),
                iid: 8,
                discussion_id: None,
            },
            Some("looks good\n/approve\u{c}\n/merge\u{b}"),
        );
        r.exec.execute(&p, &tap()).await.unwrap();
        assert_eq!(
            r.gitlab.log()[0],
            format!("create_note Issue g/r8 looks good\n\\/approve\n\\/merge\n\n{AI_FOOTER}")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn approvals_need_the_reviewed_head_and_an_unchanged_mr() {
        let key = reviewed_head_key(Uuid::nil(), "g/r", 3);
        let cases: [(Option<&str>, MrRef, &str); 5] = [
            (Some("head1 main"), mr_ref("g/r", 3, "head1"), "ok"),
            (None, mr_ref("g/r", 3, "head1"), "refused"),
            (Some("head1 main"), mr_ref("g/r", 3, "head2"), "stale"),
            (
                Some("head1 main"),
                MrRef {
                    target_branch: "release".into(),
                    ..mr_ref("g/r", 3, "head1")
                },
                "stale",
            ),
            (
                Some("head1 main"),
                MrRef {
                    open: false,
                    ..mr_ref("g/r", 3, "head1")
                },
                "stale",
            ),
        ];
        for (record, mr, expect) in cases {
            let r = rig(FakeGitlab::with_mr(mr));
            if let Some(record) = record {
                r.store
                    .put_cached(&key, REVIEWED_HEAD_VERSION, record)
                    .unwrap();
            }
            let p = proposal(ActionKind::MrApprove, mr_target(None), None);
            let result = r.exec.execute(&p, &tap()).await;
            let got = match &result {
                Ok(_) => "ok",
                Err(ExecError::Refused(_)) => "refused",
                Err(ExecError::Stale(_)) => "stale",
                Err(_) => "other",
            };
            assert_eq!(got, expect, "{result:?}");
            let approved = r.gitlab.log().contains(&"approve g/r!3 head1".to_owned());
            assert_eq!(approved, expect == "ok");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_branch_pushes_check_the_mr_and_always_remove_the_worktree() {
        let fork = MrRef {
            from_fork: true,
            ..mr_ref("g/r", 3, "head1")
        };
        let other_branch = MrRef {
            source_branch: "other".into(),
            ..mr_ref("g/r", 3, "head1")
        };
        let cases = [
            (mr_ref("g/r", 3, "head1"), None, "ok", true),
            (mr_ref("g/r", 3, "head2"), None, "stale", false),
            (fork, None, "refused", false),
            (other_branch, None, "refused", false),
            (
                mr_ref("g/r", 3, "head1"),
                Some(RepoError::RemoteMoved {
                    expected: "head1".into(),
                    found: "head9".into(),
                }),
                "stale",
                true,
            ),
            (
                mr_ref("g/r", 3, "head1"),
                Some(RepoError::Git {
                    command: "push".into(),
                    stderr: "denied".into(),
                }),
                "failed",
                true,
            ),
        ];
        for (mr, push_error, expect, pushes) in cases {
            let r = rig(FakeGitlab::with_mr(mr));
            *r.repos.push_error.borrow_mut() = push_error;
            let mut p = proposal(ActionKind::PushReviewBranch, branch_target("feature"), None);
            p.prepared = Some(prepared("feature", Some("head1")));
            let result = r.exec.execute(&p, &tap()).await;
            let got = match &result {
                Ok(_) => "ok",
                Err(e) => match e.outcome() {
                    AuditOutcome::Stale => "stale",
                    AuditOutcome::Refused => "refused",
                    _ => "failed",
                },
            };
            assert_eq!(got, expect, "{result:?}");
            let log = r.repos.log();
            assert_eq!(log.last().unwrap(), "remove /state/worktrees/w9", "{log:?}");
            assert_eq!(
                log.iter().any(|l| l.starts_with("push ")),
                pushes,
                "{log:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pushes_refuse_the_default_branch_and_missing_commits() {
        let r = rig(FakeGitlab::with_mr(mr_ref("g/r", 3, "head1")));
        let mut p = proposal(ActionKind::PushReviewBranch, branch_target("main"), None);
        p.prepared = Some(prepared("main", Some("head1")));
        assert!(matches!(
            r.exec.execute(&p, &tap()).await,
            Err(ExecError::Refused(_))
        ));

        let missing = proposal(ActionKind::PushReviewBranch, branch_target("feature"), None);
        assert!(matches!(
            r.exec.execute(&missing, &tap()).await,
            Err(ExecError::Refused(_))
        ));

        let mut mismatched = proposal(ActionKind::PushReviewBranch, branch_target("feature"), None);
        mismatched.prepared = Some(prepared("other", Some("head1")));
        assert!(matches!(
            r.exec.execute(&mismatched, &tap()).await,
            Err(ExecError::Refused(_))
        ));
        assert!(!r.repos.log().iter().any(|l| l.starts_with("push ")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn standin_branch_pushes() {
        let r = rig(FakeGitlab::default());
        let mut p = proposal(
            ActionKind::PushStandinBranch,
            branch_target("standin/fix-a"),
            None,
        );
        p.decision = PolicyDecision::Auto;
        p.prepared = Some(prepared("standin/fix-a", None));
        let out = r.exec.execute(&p, &Approver::Policy).await.unwrap();
        assert_eq!(out, "Pushed c0ffee12 to standin/fix-a");

        // A new branch that appeared meanwhile is not overwritten.
        let gitlab = FakeGitlab::default();
        gitlab.branches.borrow_mut().push("standin/fix-a".into());
        let r = rig(gitlab);
        let result = r.exec.execute(&p, &Approver::Policy).await;
        assert!(matches!(result, Err(ExecError::Stale(_))));
        assert_eq!(r.repos.log(), vec!["remove /state/worktrees/w9"]);

        let mut outside = proposal(
            ActionKind::PushStandinBranch,
            branch_target("feature"),
            None,
        );
        outside.prepared = Some(prepared("feature", None));
        assert!(matches!(
            r.exec.execute(&outside, &tap()).await,
            Err(ExecError::Refused(_))
        ));
    }

    fn mr_change(branch: &str) -> ChangeSpec {
        ChangeSpec {
            project: "g/r".into(),
            branch: branch.into(),
            base_branch: "main".into(),
            commit_message: "fix: a".into(),
            mr_title: Some("fix: a \u{2014} b".into()),
            mr_description: Some("Why.\n/merge\n_[Drafted with AI assistant]_".into()),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mr_open_pushes_then_opens_with_neutralized_text() {
        let r = rig(FakeGitlab::default());
        let mut p = proposal(ActionKind::MrOpen, branch_target("standin/a"), None);
        p.draft.change = Some(mr_change("standin/a"));
        p.prepared = Some(prepared("standin/a", None));
        let out = r.exec.execute(&p, &tap()).await.unwrap();
        assert!(out.starts_with("Opened https://"), "{out}");
        assert_eq!(r.repos.log()[0], "push standin/a c0ffee1234567890 None");
        let created = r
            .gitlab
            .log()
            .into_iter()
            .find(|l| l.starts_with("create_mr"))
            .unwrap();
        assert_eq!(
            created,
            "create_mr g/r standin/a->main fix: a - b | Why.\n\\/merge\n_[Drafted with AI assistant]_"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mr_open_reports_a_pushed_branch_without_an_mr() {
        let gitlab = FakeGitlab::default();
        gitlab.fail_create_mr.set(true);
        let r = rig(gitlab);
        let mut p = proposal(ActionKind::MrOpen, branch_target("standin/a"), None);
        p.draft.change = Some(mr_change("standin/a"));
        p.prepared = Some(prepared("standin/a", None));
        let err = r.exec.execute(&p, &tap()).await.unwrap_err();
        assert!(matches!(&err, ExecError::Partial(text) if text.contains("pushed standin/a")));
        assert_eq!(r.repos.log().last().unwrap(), "remove /state/worktrees/w9");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mr_open_for_an_existing_branch_only_opens_the_mr() {
        let gitlab = FakeGitlab::default();
        gitlab.branches.borrow_mut().push("feature".into());
        let r = rig(gitlab);
        let mut p = proposal(ActionKind::MrOpen, branch_target("feature"), None);
        p.draft.change = Some(mr_change("feature"));
        r.exec.execute(&p, &tap()).await.unwrap();
        assert!(r.repos.log().is_empty());

        // A branch that does not exist is stale, and nothing is opened.
        let r = rig(FakeGitlab::default());
        assert!(matches!(
            r.exec.execute(&p, &tap()).await,
            Err(ExecError::Stale(_))
        ));
        assert!(!r.gitlab.log().iter().any(|l| l.starts_with("create_mr")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discard_removes_only_prepared_worktrees() {
        let r = rig(FakeGitlab::default());
        r.exec
            .discard(&proposal(
                ActionKind::GitlabNote,
                mr_target(None),
                Some("x"),
            ))
            .await
            .unwrap();
        assert!(r.repos.log().is_empty());
        let mut p = proposal(ActionKind::PushReviewBranch, branch_target("feature"), None);
        p.prepared = Some(prepared("feature", Some("h")));
        r.exec.discard(&p).await.unwrap();
        assert_eq!(r.repos.log(), vec!["remove /state/worktrees/w9"]);
    }

    #[test]
    fn audit_targets_read_as_words() {
        assert_eq!(describe_target(&ActionTarget::OwnerDm), "the owner's DM");
        assert_eq!(
            describe_target(&mr_target(Some("d1"))),
            "MR g/r!3 discussion d1"
        );
        assert_eq!(describe_target(&branch_target("x")), "branch x of g/r");
    }
}
