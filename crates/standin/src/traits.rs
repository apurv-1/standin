//! The seams between modules.
//!
//! Owner: the skeleton author. This file is frozen: change it only by agreement.
//!
//! Each trait here is implemented by exactly one production module and consumed by others:
//!
//! | Trait | Implemented in | Consumed by |
//! | --- | --- | --- |
//! | `Store` | `store.rs` | almost everything |
//! | `SlackApi` | `slack/web.rs` | slack intake and socket, notifier, context packs, bridge, executor |
//! | `GitlabApi` | `gitlab/client.rs` | gitlab intake, context packs, bridge, executor |
//! | `Harness` | `harness/claude.rs` | handlers |
//! | `ReadTable` | `bridge/server.rs` | the bridge socket server, handlers (to read the ledger) |
//! | `Notifier` | `slack/mod.rs` | daemon, handlers |
//! | `Repos` | `repos.rs` | handlers (worktrees), executor (pushes) |
//! | `Clock` | `SystemClock` here | everything that reads the time |
//!
//! Style: async methods return `LocalFuture`, a boxed future without a `Send` bound. The daemon
//! runs on a single-threaded tokio runtime, so nothing needs to be `Send`, and boxed futures keep
//! the traits usable as `&dyn Trait` and `Rc<dyn Trait>`, which makes fakes in tests easy.
//! Implement a method with `Box::pin(async move { ... })`.
//!
//! `Store` and `Clock` are synchronous on purpose: SQLite on a local file answers in microseconds,
//! and a synchronous store keeps transactions simple.
//!
//! Errors: each trait has one `thiserror` error type defined here, so callers can match on the
//! cases that matter (rate limits, stale state, budget) without knowing the implementation.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use uuid::Uuid;

use crate::model::*;

/// A boxed future that does not need to be `Send`. Every async trait method returns one.
pub type LocalFuture<'a, T> = LocalBoxFuture<'a, T>;

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// A store failure.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored JSON could not be read or written: {0}")]
    Json(#[from] serde_json::Error),
    /// A row holds a value this version cannot read, for example an unknown status.
    #[error("corrupt row: {0}")]
    Corrupt(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// A Slack or GitLab API failure.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The request did not get an HTTP response: DNS, TLS, connection reset, timeout.
    #[error("network: {0}")]
    Network(String),
    /// HTTP 429, or Slack's `ratelimited`. Wait `retry_after` before the next call to this method.
    #[error("rate limited, retry after {retry_after:?}")]
    RateLimited { retry_after: Duration },
    /// The token is missing, wrong, revoked, or lacks a scope.
    #[error("auth: {0}")]
    Auth(String),
    /// The object does not exist or is not visible to the token.
    #[error("not found: {0}")]
    NotFound(String),
    /// Any other non-success HTTP status. `body` is cut to a few hundred bytes.
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    /// Slack answered `ok: false` with this error code.
    #[error("slack error: {0}")]
    Slack(String),
    /// The response did not have the expected shape.
    #[error("unexpected response: {0}")]
    Decode(String),
}

impl ApiError {
    /// True when the same call may succeed later without any change: network errors, rate limits
    /// and 5xx responses.
    pub fn is_transient(&self) -> bool {
        match self {
            ApiError::Network(_) | ApiError::RateLimited { .. } => true,
            ApiError::Http { status, .. } => *status >= 500,
            _ => false,
        }
    }
}

/// A model run failure.
#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    /// The CLI could not be started.
    #[error("could not start the agent CLI: {0}")]
    Spawn(String),
    /// The run hit its timeout and was killed. A killed run prints no result line, so `cost_usd`
    /// is the run's budget, a conservative figure for the daily cap, unless a result line came.
    /// `session_id` is the session the stream reported before the kill, when it reported one.
    #[error("run timed out after {after:?}")]
    Timeout {
        after: Duration,
        cost_usd: f64,
        session_id: Option<String>,
    },
    /// The daemon is stopping and killed the run.
    #[error("run aborted: standin is stopping")]
    Aborted,
    /// The run stopped at `--max-budget-usd`.
    #[error("run hit its budget of {budget_usd} USD")]
    Budget { budget_usd: f64, cost_usd: f64 },
    /// The CLI exited with a failure. `tail` is the end of its result or stderr.
    #[error("agent CLI exited with {code:?}: {tail}")]
    Exit {
        code: Option<i32>,
        tail: String,
        /// Cost the CLI reported before failing, so it still counts toward the day.
        cost_usd: f64,
    },
    /// The run finished without structured output, or with output that does not match the schema.
    /// `cost_usd` is what the result line reported, or the run's budget when no result line came.
    #[error("run returned no valid structured output: {detail}")]
    Output { detail: String, cost_usd: f64 },
    /// `--resume` named a session the CLI no longer has. Start a new session.
    #[error("session {0} cannot be resumed")]
    SessionGone(String),
}

impl HarnessError {
    /// Cost the failed run still used, for the daily cap.
    pub fn cost_usd(&self) -> f64 {
        match self {
            HarnessError::Budget { cost_usd, .. }
            | HarnessError::Exit { cost_usd, .. }
            | HarnessError::Timeout { cost_usd, .. }
            | HarnessError::Output { cost_usd, .. } => *cost_usd,
            _ => 0.0,
        }
    }
}

/// A bridge read failure. The text goes back to the model as a tool error.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// The run token is unknown or the run already finished.
    #[error("unknown or finished run")]
    UnknownRun,
    /// The arguments are invalid or outside what the table allows, for example a project outside
    /// `gitlab.projects`.
    #[error("refused: {0}")]
    Refused(String),
    /// The run made more calls than allowed.
    #[error("read call limit reached")]
    TooManyCalls,
    #[error(transparent)]
    Api(#[from] ApiError),
}

/// A failure while showing something to the owner.
#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    #[error(transparent)]
    Api(#[from] ApiError),
    /// The card could not be built, for example text over Slack's limits that could not be cut.
    #[error("card: {0}")]
    Card(String),
}

/// A git or worktree failure.
#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    /// git exited with a failure. `stderr` is cut to a few hundred bytes.
    #[error("git {command} failed: {stderr}")]
    Git { command: String, stderr: String },
    /// The operation is not allowed: a push to a fork, to the default branch, or a non-fast-forward.
    #[error("refused: {0}")]
    Refused(String),
    /// The remote branch moved away from the expected sha.
    #[error("remote moved: expected {expected}, found {found}")]
    RemoteMoved { expected: String, found: String },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

// ---------------------------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------------------------

/// SQLite-backed state: events, conversations with session ids, proposals, cursors, runs, the
/// context cache and the audit table. Synchronous; see the module docs.
pub trait Store {
    // Events

    /// Inserts an event with `status` (`New` or `Skipped`) and creates or touches its conversation.
    /// For a `New` event the conversation becomes `Waiting` with `due_at` set to `due_at`, and its
    /// lane and top trust are raised to match the event. Returns `None` when the key already
    /// exists, in any status.
    fn insert_event(
        &self,
        event: NewEvent,
        status: EventStatus,
        due_at: Timestamp,
    ) -> Result<Option<Event>, StoreError>;

    /// True when an event with this key exists, in any status.
    fn has_event(&self, key: &EventKey) -> Result<bool, StoreError>;

    fn count_events(&self, status: EventStatus) -> Result<u64, StoreError>;

    /// Atomically takes the next due conversation and marks it `Running` and its `New` events
    /// `Processing`. Order: owner lane first, then by top trust priority, then by `due_at`.
    /// Conversations already `Running` are never returned.
    fn claim_next(&self, now: Timestamp) -> Result<Option<WorkItem>, StoreError>;

    /// Finishes a claimed conversation: sets the events to `status` with `error`, and puts the
    /// conversation back to `Idle`, or to `Waiting` when new events arrived during the run.
    fn finish_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        status: EventStatus,
        error: Option<&str>,
    ) -> Result<(), StoreError>;

    /// Puts claimed events back to `New` after a transient failure, adds one to their attempts,
    /// and makes the conversation due again at `retry_at`.
    fn retry_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        retry_at: Timestamp,
    ) -> Result<(), StoreError>;

    /// Puts claimed events back to `New` without counting an attempt, because they never ran:
    /// their conversation was busy with a follow-up. The conversation is due again at `retry_at`.
    fn requeue_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        retry_at: Timestamp,
    ) -> Result<(), StoreError>;

    /// At startup: every `Processing` event and `Running` conversation left by a crash goes back
    /// to `New` and `Waiting`. Returns how many conversations were recovered.
    ///
    /// An event that already has proposals was past its run, so some actions may have gone out.
    /// It is marked `Failed` with `store::INTERRUPTED` instead, so nothing is repeated.
    fn recover_interrupted(&self, now: Timestamp) -> Result<u64, StoreError>;

    /// Call before `recover_interrupted`: the conversations whose interrupted events already have
    /// proposals, which recovery fails instead of requeueing, so the daemon can tell the owner.
    fn interrupted_with_proposals(&self) -> Result<Vec<ConversationKey>, StoreError> {
        Ok(Vec::new())
    }

    /// The latest events of a conversation, newest last, at most `limit`.
    fn recent_events(
        &self,
        conversation: &ConversationKey,
        limit: usize,
    ) -> Result<Vec<Event>, StoreError>;

    /// The event of this conversation whose sender is the least trusted, the newest among equals,
    /// in any status. Promote events do not count, because they carry the owner's "do it", not
    /// the conversation's content. A promoted run is judged by this author's tier.
    fn least_trusted_author(
        &self,
        conversation: &ConversationKey,
    ) -> Result<Option<Event>, StoreError> {
        let events = self.recent_events(conversation, usize::MAX)?;
        Ok(events
            .into_iter()
            .filter(|e| !matches!(e.payload, EventPayload::Promote(_)))
            // `max_by_key` keeps the last of equal elements, and the newest event comes last.
            .max_by_key(|e| e.trust.priority()))
    }

    // Conversations

    fn conversation(&self, key: &ConversationKey) -> Result<Option<Conversation>, StoreError>;

    /// The newest owner DM conversation on this channel, used to decide whether a DM continues it
    /// or starts the new day's one.
    fn latest_owner_dm(&self, channel: &str) -> Result<Option<Conversation>, StoreError>;

    /// Stores the session to resume next time, or clears it with `None`. Does nothing when the
    /// session's lane differs from the conversation's lane (a research run that finished after a
    /// promotion) or when the conversation does not exist.
    fn set_session(
        &self,
        key: &ConversationKey,
        session: Option<&SessionRef>,
    ) -> Result<(), StoreError>;

    /// The owner's "do it": stores `event` (a `EventPayload::Promote`) as `New`, due at `due_at`,
    /// and moves its conversation to the owner lane, in one transaction. The session is cleared,
    /// because a session never changes lanes. The promote event does not raise the conversation's
    /// top trust.
    ///
    /// Only a conversation in the research lane is promoted. Returns `None`, and changes nothing,
    /// when the conversation does not exist, is not in the research lane, or the event key exists.
    ///
    /// The promotion covers one unit of work: when the run that holds the promote event ends
    /// (`finish_work`, or `recover_interrupted` failing it), the conversation goes back to the
    /// lane of its top trust and its owner lane session is dropped.
    fn promote(&self, event: NewEvent, due_at: Timestamp) -> Result<Option<Event>, StoreError>;

    /// Remembers the one card of this conversation in the owner's DM.
    fn set_card(&self, key: &ConversationKey, card: &MessageRef) -> Result<(), StoreError>;

    // Proposals

    /// Stores a proposal. A new `Pending` proposal supersedes the `Pending` proposals of other
    /// runs in the same conversation (status `Superseded`, result `store::SUPERSEDED`), which keeps
    /// one live card per conversation.
    fn insert_proposal(&self, proposal: NewProposal) -> Result<Proposal, StoreError>;

    /// Marks the `Pending` proposals of a conversation that other runs made as `Superseded`. A
    /// finished run's answer replaces whatever earlier runs still had waiting, even when the run
    /// asks nothing new. Returns how many were superseded.
    fn supersede_pending(&self, key: &ConversationKey, run_id: Uuid) -> Result<u64, StoreError>;

    fn proposal(&self, id: RowId) -> Result<Option<Proposal>, StoreError>;

    /// Moves a proposal from `from` to `to`. Returns false and changes nothing when the current
    /// status is not `from`. This guards against double execution on double taps.
    fn transition_proposal(
        &self,
        id: RowId,
        from: ProposalStatus,
        to: ProposalStatus,
        result: Option<&str>,
    ) -> Result<bool, StoreError>;

    /// Replaces the text of a `Pending` proposal after an Edit. Returns false when it is no longer
    /// pending.
    fn set_proposal_text(&self, id: RowId, text: &str) -> Result<bool, StoreError>;

    fn proposals_with_status(&self, status: ProposalStatus) -> Result<Vec<Proposal>, StoreError>;

    /// Pending proposals of one conversation, oldest first.
    fn pending_for(&self, key: &ConversationKey) -> Result<Vec<Proposal>, StoreError>;

    /// Marks every `Pending` proposal whose `expires_at` is before `now` as `Expired`, and returns
    /// them so their cards can be redrawn.
    fn expire_proposals(&self, now: Timestamp) -> Result<Vec<Proposal>, StoreError>;

    // Cursors and cache

    fn cursor(&self, key: &str) -> Result<Option<String>, StoreError>;

    fn set_cursor(&self, key: &str, value: &str) -> Result<(), StoreError>;

    /// A cached context piece, only when it was stored for exactly this `version`.
    fn cached(&self, key: &str, version: &str) -> Result<Option<String>, StoreError>;

    fn put_cached(&self, key: &str, version: &str, value: &str) -> Result<(), StoreError>;

    // Runs and audit

    fn record_run(&self, run: &RunRecord) -> Result<(), StoreError>;

    /// Runs and spend since `since`, for the daily caps.
    fn usage_since(&self, since: Timestamp) -> Result<Usage, StoreError>;

    /// Appends to the audit table. There is no update or delete.
    fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError>;

    /// The newest audit entries, newest first.
    fn recent_audit(&self, limit: usize) -> Result<Vec<AuditEntry>, StoreError>;

    // Retention

    /// Deletes what is older than `cutoff`: idle conversations that received no event since it,
    /// with their events and proposals, and runs and cache entries from before it. A conversation
    /// with work waiting or a card still open is kept. The keys of deleted events are kept, so
    /// `insert_event` still refuses them. The audit table is never touched. Returns how many
    /// conversations were deleted.
    fn prune_before(&self, cutoff: Timestamp) -> Result<u64, StoreError>;
}

// ---------------------------------------------------------------------------------------------
// Slack
// ---------------------------------------------------------------------------------------------

/// Which Slack token a call uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlackIdentity {
    /// `xoxb-`: the standin bot. Cards and answers in the owner's DM.
    Bot,
    /// `xoxp-`: the owner. Reads, search, and approved posts as the owner.
    Owner,
}

/// Who a token belongs to, from `auth.test`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackAuth {
    pub user_id: String,
    pub team_id: String,
    pub bot_id: Option<String>,
}

/// A message to post. Implementations always send `unfurl_links: false` and `unfurl_media: false`.
#[derive(Debug, Clone, PartialEq)]
pub struct OutgoingMessage {
    pub channel: String,
    /// Reply in this thread. `None` posts a top-level message; an empty value is never sent.
    pub thread_ts: Option<String>,
    /// Fallback text, already escaped by the caller.
    pub text: String,
    /// Block Kit blocks, or `None` for a plain message.
    pub blocks: Option<serde_json::Value>,
}

/// One page of `search.messages`.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchPage {
    /// Matches with `permalink` set, newest first as Slack returns them.
    pub messages: Vec<SlackMessage>,
    pub page: u32,
    pub pages: u32,
}

/// The Slack Web API, as far as standin uses it. Implementations never retry a post on their own,
/// because a post whose response was lost must fail visibly instead of being sent twice.
pub trait SlackApi {
    fn auth_test(&self, identity: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>>;

    /// `conversations.open` with the bot token. Returns the DM channel id.
    fn open_dm<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>>;

    /// `chat.postMessage`.
    fn post_message<'a>(
        &'a self,
        identity: SlackIdentity,
        message: &'a OutgoingMessage,
    ) -> LocalFuture<'a, Result<MessageRef, ApiError>>;

    /// `chat.update` with the bot token, for cards.
    fn update_message<'a>(
        &'a self,
        at: &'a MessageRef,
        text: &'a str,
        blocks: Option<&'a serde_json::Value>,
    ) -> LocalFuture<'a, Result<(), ApiError>>;

    /// `views.open` with the bot token, for the Edit and Answer modals.
    fn open_view<'a>(
        &'a self,
        trigger_id: &'a str,
        view: &'a serde_json::Value,
    ) -> LocalFuture<'a, Result<(), ApiError>>;

    /// `search.messages` with the owner token, sorted by timestamp.
    fn search_messages<'a>(
        &'a self,
        query: &'a str,
        page: u32,
    ) -> LocalFuture<'a, Result<SearchPage, ApiError>>;

    /// `conversations.replies` with the owner token: the thread, oldest first, at most `limit`
    /// (the newest ones when there are more).
    fn thread<'a>(
        &'a self,
        channel: &'a str,
        thread_ts: &'a str,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>>;

    /// `conversations.history` with the owner token: messages before `before_ts` (or the newest),
    /// oldest first, at most `limit`.
    fn history<'a>(
        &'a self,
        channel: &'a str,
        before_ts: Option<&'a str>,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>>;

    /// Display name of a user, cached by the implementation.
    fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>>;

    /// Channel name with a leading "#", or an empty string for DMs. Cached by the implementation.
    fn channel_name<'a>(&'a self, channel: &'a str) -> LocalFuture<'a, Result<String, ApiError>>;

    /// `chat.getPermalink`.
    fn permalink<'a>(
        &'a self,
        channel: &'a str,
        ts: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>>;

    /// `apps.connections.open` with the app token: a fresh Socket Mode websocket URL.
    fn socket_url(&self) -> LocalFuture<'_, Result<url::Url, ApiError>>;
}

// ---------------------------------------------------------------------------------------------
// GitLab
// ---------------------------------------------------------------------------------------------

/// The token owner, from `GET /user`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlabUser {
    pub id: u64,
    pub username: String,
}

/// A merge request to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMergeRequest {
    pub source_branch: String,
    pub target_branch: String,
    pub title: String,
    /// Already passed through quick action neutralization by the executor.
    pub description: String,
}

/// The GitLab REST API, as far as standin uses it. `project` arguments take a full path or a
/// numeric id; implementations URL-encode them.
pub trait GitlabApi {
    /// `GET /user`, cached after the first call.
    fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>>;

    /// `GET /todos?state=pending`, all pages.
    fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>>;

    fn mark_todo_done(&self, id: u64) -> LocalFuture<'_, Result<(), ApiError>>;

    /// `GET /merge_requests?scope=created_by_me&state=opened&updated_after=...`, all pages.
    fn my_open_mrs(
        &self,
        updated_after: Option<Timestamp>,
    ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>>;

    /// A fresh copy of one MR. The executor uses it to re-check the head right before acting.
    fn mr<'a>(&'a self, project: &'a str, iid: u64) -> LocalFuture<'a, Result<MrRef, ApiError>>;

    /// The MR description as Markdown, empty when it has none. Read for context packs only.
    /// The default returns an empty description, so fakes need not implement it.
    fn mr_description<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        let _ = (project, iid);
        Box::pin(async { Ok(String::new()) })
    }

    /// Changed files with diffs.
    fn mr_changes<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>>;

    /// All discussions of an MR, resolved or not, oldest first.
    fn mr_discussions<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>>;

    /// The head pipeline of an MR, if any.
    fn head_pipeline<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>>;

    /// Failed jobs of a pipeline with their log tails. Downloads traces, so call it only for a
    /// pipeline not seen before.
    fn failed_jobs<'a>(
        &'a self,
        project: &'a str,
        pipeline_id: u64,
    ) -> LocalFuture<'a, Result<Vec<FailedJob>, ApiError>>;

    /// The last `max_bytes` of a job log.
    fn job_log_tail<'a>(
        &'a self,
        project: &'a str,
        job_id: u64,
        max_bytes: usize,
    ) -> LocalFuture<'a, Result<String, ApiError>>;

    /// MRs matching a text search, optionally in one project.
    fn search_mrs<'a>(
        &'a self,
        query: &'a str,
        project: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>>;

    /// A file's text at a ref (the default branch when `git_ref` is `None`).
    fn file<'a>(
        &'a self,
        project: &'a str,
        path: &'a str,
        git_ref: Option<&'a str>,
    ) -> LocalFuture<'a, Result<String, ApiError>>;

    fn project<'a>(&'a self, project: &'a str) -> LocalFuture<'a, Result<ProjectInfo, ApiError>>;

    fn branch_exists<'a>(
        &'a self,
        project: &'a str,
        branch: &'a str,
    ) -> LocalFuture<'a, Result<bool, ApiError>>;

    /// Posts a top-level note. Returns its web URL.
    fn create_note<'a>(
        &'a self,
        target: &'a NoteTarget,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>>;

    /// Replies inside a discussion. Returns the note's web URL.
    fn reply_to_discussion<'a>(
        &'a self,
        target: &'a NoteTarget,
        discussion_id: &'a str,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>>;

    /// Approves an MR only at exactly `sha`. GitLab rejects the call when the head moved.
    fn approve_mr<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
        sha: &'a str,
    ) -> LocalFuture<'a, Result<(), ApiError>>;

    /// Opens an MR that removes its source branch on merge. Returns its web URL.
    fn create_mr<'a>(
        &'a self,
        project: &'a str,
        mr: &'a NewMergeRequest,
    ) -> LocalFuture<'a, Result<String, ApiError>>;
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

/// What the CLI reports on its `system/init` line, before any model call.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HarnessInit {
    /// Every tool name the session would have, built-in and connector.
    pub tools: Vec<String>,
    /// MCP servers and their status, for example ("standin", "connected").
    pub mcp_servers: Vec<(String, String)>,
    pub model: String,
}

/// An agent CLI that runs headless sessions. Claude Code is the first implementation.
///
/// Dropping a returned future kills the child process, so the daemon aborts a run by dropping it.
pub trait Harness {
    fn kind(&self) -> HarnessKind;

    /// Starts the CLI with the owner's setup just far enough to read its init line, then stops it.
    /// No model call is made. Used at startup to build the connector allowlist.
    fn probe(&self, cwd: &Path) -> LocalFuture<'_, Result<HarnessInit, HarnessError>>;

    /// Runs one session, new or resumed, to completion.
    fn run(&self, request: RunRequest) -> LocalFuture<'_, Result<RunResult, HarnessError>>;
}

// ---------------------------------------------------------------------------------------------
// Bridge reads
// ---------------------------------------------------------------------------------------------

/// The daemon-side table of read-only calls behind `standin mcp-read`.
///
/// Each research lane run gets a random token. The bridge process presents it with every call,
/// so a call is always tied to one run, and every result lands in that run's evidence ledger.
pub trait ReadTable {
    /// Opens a ledger for a run and returns the token to hand to its bridge process.
    fn open_run(&self, run_id: Uuid) -> String;

    /// Closes the run's ledger and returns it. Later calls with its token fail with `UnknownRun`.
    fn close_run(&self, run_id: Uuid) -> Vec<ReadCall>;

    /// Serves one call and records it in the ledger, failed or not.
    fn call<'a>(
        &'a self,
        token: &'a str,
        request: ReadRequest,
    ) -> LocalFuture<'a, Result<ReadResponse, ReadError>>;
}

// ---------------------------------------------------------------------------------------------
// Owner notifications
// ---------------------------------------------------------------------------------------------

/// Everything standin shows the owner, in the DM with the bot.
pub trait Notifier {
    /// Draws a card. With `existing`, updates that message in place; otherwise posts a new one.
    /// One card per conversation: callers pass the conversation's card when it has one.
    fn show_card<'a>(
        &'a self,
        card: &'a CardView,
        existing: Option<&'a MessageRef>,
    ) -> LocalFuture<'a, Result<MessageRef, NotifyError>>;

    /// Opens the Edit or Answer modal for a card.
    fn open_modal<'a>(
        &'a self,
        trigger_id: &'a str,
        card: &'a CardView,
        kind: SubmissionKind,
    ) -> LocalFuture<'a, Result<(), NotifyError>>;

    /// Posts plain text to the owner: answers, status replies, pause notices. Escaped, unfurls off,
    /// em dashes replaced. `thread_ts` threads the reply under an owner DM.
    fn tell<'a>(
        &'a self,
        text: &'a str,
        thread_ts: Option<&'a str>,
    ) -> LocalFuture<'a, Result<MessageRef, NotifyError>>;
}

// ---------------------------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------------------------

/// A fresh worktree for an owner lane run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub dir: PathBuf,
    /// The commit checked out.
    pub base_sha: String,
}

/// A commit made in a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    /// `git show --stat` of the commit, without the message.
    pub diff_stat: String,
    /// Paths the commit touches.
    pub files: Vec<String>,
}

/// Managed bare clones and worktrees under the state directory. Never touches the owner's own
/// checkouts. git runs as child processes.
pub trait Repos {
    /// Fetches `git_ref` (a branch, or `refs/merge-requests/<iid>/head`) of the project and creates a
    /// fresh detached worktree at it.
    fn worktree<'a>(
        &'a self,
        project: &'a ProjectInfo,
        git_ref: &'a str,
    ) -> LocalFuture<'a, Result<Worktree, RepoError>>;

    /// Stages everything in the worktree and commits it with the owner's identity, `Signed-off-by`,
    /// and a signature when a signing key is configured. `None` when there is nothing to commit.
    fn commit_all<'a>(
        &'a self,
        worktree: &'a Path,
        message: &'a str,
    ) -> LocalFuture<'a, Result<Option<Commit>, RepoError>>;

    /// Pushes `change.commit_sha` to `change.branch` with a lease on `change.base_sha` (or as a
    /// new branch when it is `None`). Never plain force, never the default branch, never a fork.
    fn push<'a>(&'a self, change: &'a PreparedChange) -> LocalFuture<'a, Result<(), RepoError>>;

    /// Removes a worktree. Fine to call for one that is already gone.
    fn remove<'a>(&'a self, worktree: &'a Path) -> LocalFuture<'a, Result<(), RepoError>>;

    /// Removes every worktree not in `keep`. Run at startup.
    fn sweep<'a>(&'a self, keep: &'a [PathBuf]) -> LocalFuture<'a, Result<(), RepoError>>;
}

// ---------------------------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------------------------

/// The time source. Tests use `ManualClock`.
pub trait Clock {
    fn now(&self) -> Timestamp;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        chrono::Utc::now()
    }
}

/// A clock that only moves when told. For tests in any module.
#[derive(Debug)]
pub struct ManualClock(std::cell::Cell<Timestamp>);

impl ManualClock {
    pub fn new(start: Timestamp) -> Self {
        ManualClock(std::cell::Cell::new(start))
    }

    pub fn advance(&self, by: Duration) {
        let step = chrono::Duration::from_std(by).unwrap_or(chrono::Duration::MAX);
        self.0.set(self.0.get() + step);
    }

    pub fn set(&self, to: Timestamp) {
        self.0.set(to);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        self.0.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_moves_only_when_told() {
        let start = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let clock = ManualClock::new(start);
        assert_eq!(clock.now(), start);
        clock.advance(Duration::from_secs(90));
        assert_eq!(clock.now(), start + chrono::Duration::seconds(90));
    }

    #[test]
    fn transient_api_errors_are_marked() {
        assert!(ApiError::Network("reset".into()).is_transient());
        assert!(
            ApiError::RateLimited {
                retry_after: Duration::from_secs(1)
            }
            .is_transient()
        );
        assert!(
            ApiError::Http {
                status: 502,
                body: String::new()
            }
            .is_transient()
        );
        assert!(!ApiError::Auth("invalid_auth".into()).is_transient());
        assert!(!ApiError::NotFound("x".into()).is_transient());
    }

    #[test]
    fn failed_runs_keep_their_cost() {
        let err = HarnessError::Exit {
            code: Some(1),
            tail: String::new(),
            cost_usd: 0.4,
        };
        assert_eq!(err.cost_usd(), 0.4);
        assert_eq!(HarnessError::Aborted.cost_usd(), 0.0);
    }

    // The traits must stay usable as trait objects, because the daemon and the tests hold them as
    // `Rc<dyn Trait>`. This only has to compile.
    #[allow(dead_code)]
    struct DynCompatible<'a> {
        store: &'a dyn Store,
        slack: &'a dyn SlackApi,
        gitlab: &'a dyn GitlabApi,
        harness: &'a dyn Harness,
        reads: &'a dyn ReadTable,
        notifier: &'a dyn Notifier,
        repos: &'a dyn Repos,
        clock: &'a dyn Clock,
    }
}
