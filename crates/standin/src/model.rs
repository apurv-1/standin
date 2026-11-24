//! Shared types for every module.
//!
//! Owner: the skeleton author. This file is frozen: change it only by agreement, because every
//! other module codes against it.
//!
//! What lives here:
//! - who sent something (`Trust`, `Actor`) and which lane does the work (`Lane`),
//! - what came in (`NewEvent`, `Event`, `EventPayload`) and where it belongs (`ConversationKey`),
//! - Slack and GitLab domain records (`SlackMessage`, `SlackMention`, `MrRef`, `GitlabTodo`, ...),
//! - what a model run asks for and returns (`RunRequest`, `RunResult`, `RunOutput`, `ProposalDraft`),
//! - what the policy decides and what the executor acts on (`PolicyDecision`, `Proposal`),
//! - the cards shown to the owner (`CardView`, `CardAction`, `CardSubmission`),
//! - the read-only bridge calls (`ReadRequest`, `ReadResponse`, `ReadCall`),
//! - records kept for quota and audit (`RunRecord`, `AuditEntry`).
//!
//! Types that Claude sees in its output schema (`RunOutput` and everything under it) derive
//! `JsonSchema`, and their doc comments become the field descriptions in that schema.
//! Write those comments for the model.
//!
//! This module implements no traits from `traits.rs`. It only holds data and a few pure helpers.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A point in time. Always UTC.
pub type Timestamp = DateTime<Utc>;

/// A SQLite row id.
pub type RowId = i64;

/// How long a conversation must be quiet before work starts on a burst of messages.
/// Owner DMs skip this wait and start at once.
pub const BURST_QUIET: Duration = Duration::from_secs(90);

/// After this much silence in the owner's DM with the bot, the next DM starts a new conversation.
pub const DM_SPLIT_AFTER: Duration = Duration::from_secs(2 * 60 * 60);

/// A Claude session is retired after this long without activity.
pub const SESSION_IDLE_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

/// A card waiting for the owner expires after this long.
pub const CARD_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How many of the owner's recent DMs go into the context pack for owner lane work.
pub const OWNER_RECENT_DMS: usize = 12;

// ---------------------------------------------------------------------------------------------
// Who and where
// ---------------------------------------------------------------------------------------------

/// How much standin trusts the author of a piece of text.
///
/// The tier comes only from verified ids in the event envelope, never from message text.
/// Content the owner forwards or links keeps the tier of the person who wrote it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// The owner, writing in the DM with the bot, with matching user id, team id and DM channel id.
    Owner,
    /// A person listed in `trust.people`.
    Trusted,
    /// Everyone else, including bots, guests and forwarded content.
    Other,
}

impl Trust {
    /// The lane that handles work started by this tier, before any promotion by the owner.
    pub fn lane(self) -> Lane {
        match self {
            Trust::Owner => Lane::Owner,
            Trust::Trusted | Trust::Other => Lane::Research,
        }
    }

    /// Queue priority. Lower runs first: owner work, then trusted people, then everyone else.
    pub fn priority(self) -> u8 {
        match self {
            Trust::Owner => 0,
            Trust::Trusted => 1,
            Trust::Other => 2,
        }
    }
}

/// Which kind of Claude session does the work.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// The owner's own requests. A full Claude session with the owner's setup, a sandboxed shell,
    /// file edits, subagents, and read-only connector tools.
    Owner,
    /// Everyone else's messages. A read-only session whose only tools are the `mcp-read` bridge.
    Research,
}

/// Where an event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Slack,
    Gitlab,
}

/// The author of a message or a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Actor {
    /// Slack user id ("U...") or GitLab username.
    pub id: String,
    /// Display name for prompts and cards. May be empty when it could not be resolved.
    pub name: String,
    /// True for bots and integrations. Bots are always `Trust::Other`.
    pub is_bot: bool,
}

/// The unit of context. Every event belongs to exactly one conversation.
///
/// The string form is stable and stored in SQLite:
/// - `slack:<channel>:<thread_ts>` for a Slack thread (a top-level message is its own thread root),
/// - `dm:<channel>:<opened_ts>` for the owner's DM with the bot, where `opened_ts` is the ts of the
///   first DM after at least `DM_SPLIT_AFTER` of silence,
/// - `gitlab:<project path>!<iid>` for a merge request,
/// - `gitlab:<project path>#<iid>` for an issue (GitLab todos can point at issues).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConversationKey {
    SlackThread { channel: String, thread_ts: String },
    OwnerDm { channel: String, opened_ts: String },
    MergeRequest { project: String, iid: u64 },
    Issue { project: String, iid: u64 },
}

impl fmt::Display for ConversationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConversationKey::SlackThread { channel, thread_ts } => {
                write!(f, "slack:{channel}:{thread_ts}")
            }
            ConversationKey::OwnerDm { channel, opened_ts } => {
                write!(f, "dm:{channel}:{opened_ts}")
            }
            ConversationKey::MergeRequest { project, iid } => write!(f, "gitlab:{project}!{iid}"),
            ConversationKey::Issue { project, iid } => write!(f, "gitlab:{project}#{iid}"),
        }
    }
}

/// The text is not a valid `ConversationKey`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a conversation key: {0:?}")]
pub struct ParseKeyError(pub String);

impl FromStr for ConversationKey {
    type Err = ParseKeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || ParseKeyError(s.to_owned());
        let two = |rest: &str| -> Option<(String, String)> {
            let (a, b) = rest.split_once(':')?;
            (!a.is_empty() && !b.is_empty() && !b.contains(':'))
                .then(|| (a.to_owned(), b.to_owned()))
        };
        if let Some(rest) = s.strip_prefix("slack:") {
            let (channel, thread_ts) = two(rest).ok_or_else(bad)?;
            return Ok(ConversationKey::SlackThread { channel, thread_ts });
        }
        if let Some(rest) = s.strip_prefix("dm:") {
            let (channel, opened_ts) = two(rest).ok_or_else(bad)?;
            return Ok(ConversationKey::OwnerDm { channel, opened_ts });
        }
        if let Some(rest) = s.strip_prefix("gitlab:") {
            // Project paths never contain "!" or "#", so the last one separates the iid.
            let (project, iid, is_mr) = match (rest.rfind('!'), rest.rfind('#')) {
                (Some(i), None) => (&rest[..i], &rest[i + 1..], true),
                (None, Some(i)) => (&rest[..i], &rest[i + 1..], false),
                _ => return Err(bad()),
            };
            let iid: u64 = iid.parse().map_err(|_| bad())?;
            if project.is_empty() {
                return Err(bad());
            }
            let project = project.to_owned();
            return Ok(if is_mr {
                ConversationKey::MergeRequest { project, iid }
            } else {
                ConversationKey::Issue { project, iid }
            });
        }
        Err(bad())
    }
}

impl Serialize for ConversationKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ConversationKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for ConversationKey {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ConversationKey".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

// ---------------------------------------------------------------------------------------------
// Slack records
// ---------------------------------------------------------------------------------------------

/// How a Slack message reached standin. Used for logs and to pick the trust check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SlackDelivery {
    /// A bot event over Socket Mode (`message.im` to the bot).
    BotEvent,
    /// A user event over Socket Mode, delivered for a conversation the owner is in.
    UserEvent,
    /// Found by the `search.messages` safety sweep.
    Sweep,
}

/// One Slack message as the Web API or an event delivers it, already decoded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SlackMessage {
    pub channel: String,
    pub ts: String,
    /// Thread root ts. `None` for a message that is not in a thread.
    pub thread_ts: Option<String>,
    /// Author user id. `None` for some bot and system messages.
    pub user: Option<String>,
    /// Set when a bot or integration posted the message.
    pub bot_id: Option<String>,
    /// Team id of the author, when the payload carries it.
    pub team: Option<String>,
    /// Slack's `subtype`, for example "message_changed" or "bot_message". `None` for a plain message.
    pub subtype: Option<String>,
    /// Slack's `channel_type`: "im", "mpim", "channel" or "group", when known.
    pub channel_type: Option<String>,
    /// Raw Slack text with `<@U...>` and `<!subteam^S...>` tokens kept.
    pub text: String,
    /// Permalink, when the API returned one (search results do).
    pub permalink: Option<String>,
}

impl SlackMessage {
    /// The thread this message belongs to: its `thread_ts`, or its own `ts` for a top-level message.
    pub fn thread_root(&self) -> &str {
        self.thread_ts.as_deref().unwrap_or(&self.ts)
    }
}

/// Who a mention named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum MentionTarget {
    /// `<@U...>` with the owner's user id.
    Owner,
    /// `<!subteam^S...>` or `<@S...>` with one of `slack.group_ids`.
    Group(String),
}

/// A Slack message that mentions the owner or one of the owner's groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SlackMention {
    pub message: SlackMessage,
    /// Channel name with a leading "#", or empty for a DM or group DM.
    pub channel_name: String,
    pub author: Actor,
    pub target: MentionTarget,
    pub delivery: SlackDelivery,
}

/// A DM the owner wrote to the bot. Verified by user id, team id and DM channel id before it
/// becomes this type. This is the only instruction source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OwnerDm {
    pub channel: String,
    pub ts: String,
    pub text: String,
    /// Set when the text is one of the DM commands rather than an instruction.
    pub command: Option<OwnerCommand>,
}

/// Commands the owner can type in the DM with the bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OwnerCommand {
    /// Stop all new runs and actions.
    Pause,
    /// Undo `Pause`.
    Resume,
    /// Queue, running work and pending cards.
    Status,
    /// Today's runs and spend against the caps.
    Budget,
    /// The last audit entries.
    Log,
    /// "do it": run the research lane work behind one card once more, in the owner lane.
    Promote,
}

/// A reference to a posted Slack message.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct MessageRef {
    pub channel: String,
    pub ts: String,
}

/// What standin posted in the owner's DM, remembered by the message's ts so the owner's DM
/// history can tell standin's own words from other people's text. It is kept in the store's cache
/// under `DmPost::key`, with `DmPost::VERSION`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmPost {
    /// An answer from an owner lane run that read only what the owner wrote, so it holds no
    /// outside text.
    OwnerAnswer,
    /// The card of a conversation. It quotes other people's text and drafts.
    Card(ConversationKey),
}

impl DmPost {
    pub const VERSION: &str = "1";

    /// The cache key for the message at `ts` in the owner's DM.
    pub fn key(ts: &str) -> String {
        format!("dm_post:{ts}")
    }

    /// The cache key that marks a run as having read only the owner's text.
    pub fn owner_only_run_key(run_id: Uuid) -> String {
        format!("owner_only_run:{run_id}")
    }

    pub fn encode(&self) -> String {
        match self {
            DmPost::OwnerAnswer => "answer".into(),
            DmPost::Card(key) => format!("card {key}"),
        }
    }

    /// `None` for anything this version did not write.
    pub fn decode(text: &str) -> Option<DmPost> {
        match text {
            "answer" => Some(DmPost::OwnerAnswer),
            _ => text
                .strip_prefix("card ")
                .and_then(|key| key.parse().ok())
                .map(DmPost::Card),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GitLab records
// ---------------------------------------------------------------------------------------------

/// A merge request, always addressed through its target project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MrRef {
    /// Numeric id of the target project.
    pub project_id: u64,
    /// Full path of the target project, for example "group/sub/repo".
    pub project_path: String,
    pub iid: u64,
    pub title: String,
    pub web_url: String,
    pub source_branch: String,
    pub target_branch: String,
    /// Head commit of the source branch when the MR was read.
    pub head_sha: String,
    /// GitLab username of the author.
    pub author: String,
    /// SSH clone URL of the target project. It serves `refs/merge-requests/<iid>/head`.
    pub ssh_url: String,
    /// True when the source branch lives in a fork. standin never pushes to a fork.
    pub from_fork: bool,
    /// False once the MR is merged or closed.
    pub open: bool,
    pub draft: bool,
    pub updated_at: Timestamp,
}

impl MrRef {
    /// The conversation this MR belongs to.
    pub fn conversation(&self) -> ConversationKey {
        ConversationKey::MergeRequest {
            project: self.project_path.clone(),
            iid: self.iid,
        }
    }
}

/// A GitLab project as the executor and the repository layer need it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectInfo {
    pub id: u64,
    pub path: String,
    pub ssh_url: String,
    pub default_branch: String,
}

/// One note in a discussion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Note {
    pub id: u64,
    pub author: Actor,
    pub body: String,
    /// New-side file path for a diff note.
    pub file: Option<String>,
    /// New-side line for a diff note.
    pub line: Option<u32>,
    pub system: bool,
    pub created_at: Timestamp,
}

/// A discussion thread on an MR or an issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Discussion {
    pub id: String,
    pub resolvable: bool,
    pub resolved: bool,
    pub notes: Vec<Note>,
}

/// A pipeline of an MR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Pipeline {
    pub id: u64,
    /// GitLab status, for example "failed" or "success".
    pub status: String,
    pub sha: String,
    pub web_url: String,
}

/// A failed CI job with the tail of its log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FailedJob {
    pub id: u64,
    pub name: String,
    pub stage: String,
    pub web_url: String,
    /// Last lines of the job log, already cut by the client.
    pub log_tail: String,
}

/// One changed file of an MR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangedFile {
    pub old_path: String,
    pub new_path: String,
    pub new_file: bool,
    pub deleted: bool,
    pub renamed: bool,
    /// Unified diff. `None` when GitLab left it out because it is too large.
    pub diff: Option<String>,
}

/// GitLab's todo `action_name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TodoAction {
    Mentioned,
    DirectlyAddressed,
    ReviewRequested,
    Assigned,
    BuildFailed,
    ApprovalRequired,
    Unmergeable,
    Marked,
    /// Any action this version does not know. Kept, never handled specially.
    #[serde(other)]
    Other,
}

/// What a todo points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum TodoTargetType {
    MergeRequest,
    Issue,
    /// Commits, epics, designs and anything else. Recorded and skipped.
    Other,
}

/// A pending GitLab todo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitlabTodo {
    pub id: u64,
    pub action: TodoAction,
    pub target_type: TodoTargetType,
    pub project_id: u64,
    pub project_path: String,
    pub iid: u64,
    pub target_title: String,
    pub target_url: String,
    pub author: Actor,
    /// The note or description text that created the todo.
    pub body: String,
    pub created_at: Timestamp,
}

impl GitlabTodo {
    /// The conversation this todo belongs to: the MR or the issue it points at.
    /// `None` for target types standin does not handle.
    pub fn conversation(&self) -> Option<ConversationKey> {
        let project = self.project_path.clone();
        match self.target_type {
            TodoTargetType::MergeRequest => Some(ConversationKey::MergeRequest {
                project,
                iid: self.iid,
            }),
            TodoTargetType::Issue => Some(ConversationKey::Issue {
                project,
                iid: self.iid,
            }),
            TodoTargetType::Other => None,
        }
    }
}

/// Where a GitLab comment goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoteTarget {
    /// Project path or numeric id.
    pub project: String,
    pub noteable: Noteable,
    pub iid: u64,
}

/// The kind of object a note is posted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Noteable {
    MergeRequest,
    Issue,
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

/// The stable dedupe key of an event. Unique in the store, so seeing a thing twice handles it once.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct EventKey(pub String);

impl EventKey {
    /// Any Slack message, from the socket or the sweep: `slack:<channel>:<ts>`.
    pub fn slack(channel: &str, ts: &str) -> Self {
        EventKey(format!("slack:{channel}:{ts}"))
    }

    /// A GitLab todo: `todo:<id>`.
    pub fn todo(id: u64) -> Self {
        EventKey(format!("todo:{id}"))
    }

    /// New notes on one of the owner's MRs: `mr-note:<project>!<iid>:<highest note id>`.
    pub fn mr_note(project: &str, iid: u64, highest_note_id: u64) -> Self {
        EventKey(format!("mr-note:{project}!{iid}:{highest_note_id}"))
    }

    /// A failed pipeline on one of the owner's MRs: `pipeline:<project>!<iid>:<pipeline id>`.
    pub fn pipeline(project: &str, iid: u64, pipeline_id: u64) -> Self {
        EventKey(format!("pipeline:{project}!{iid}:{pipeline_id}"))
    }
}

impl fmt::Display for EventKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The kind of an event, as stored in its own column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    OwnerDm,
    SlackMention,
    GitlabTodo,
    MrComment,
    MrPipelineFailed,
    Promote,
}

/// What happened, with the data the handlers need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventPayload {
    /// The owner wrote to the bot. Instruction or command.
    OwnerDm(OwnerDm),
    /// Someone mentioned the owner or one of the owner's groups.
    SlackMention(SlackMention),
    /// A pending GitLab todo: mention, review request, assignment, failed build and so on.
    GitlabTodo(GitlabTodo),
    /// New unresolved notes from other people on one of the owner's MRs.
    MrComment {
        mr: MrRef,
        discussions: Vec<Discussion>,
    },
    /// The head pipeline of one of the owner's MRs failed.
    MrPipelineFailed {
        mr: MrRef,
        pipeline: Pipeline,
        jobs: Vec<FailedJob>,
    },
    /// The owner said "do it" for this research lane conversation. Its work item runs once in the
    /// owner lane. The DM is the owner's, but the conversation's content is still other people's,
    /// so this event never raises the conversation's trust and never becomes the requester.
    Promote(OwnerDm),
}

impl EventPayload {
    pub fn kind(&self) -> EventKind {
        match self {
            EventPayload::OwnerDm(_) => EventKind::OwnerDm,
            EventPayload::SlackMention(_) => EventKind::SlackMention,
            EventPayload::GitlabTodo(_) => EventKind::GitlabTodo,
            EventPayload::MrComment { .. } => EventKind::MrComment,
            EventPayload::MrPipelineFailed { .. } => EventKind::MrPipelineFailed,
            EventPayload::Promote(_) => EventKind::Promote,
        }
    }

    pub fn source(&self) -> Source {
        match self {
            EventPayload::OwnerDm(_) | EventPayload::SlackMention(_) | EventPayload::Promote(_) => {
                Source::Slack
            }
            EventPayload::GitlabTodo(_)
            | EventPayload::MrComment { .. }
            | EventPayload::MrPipelineFailed { .. } => Source::Gitlab,
        }
    }
}

/// Life cycle of an event in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventStatus {
    /// Waiting for its conversation to be picked up.
    New,
    /// Part of a run that is in progress.
    Processing,
    Done,
    Failed,
    /// Existed before the first poll, or filtered out. Remembered so it is never handled.
    Skipped,
}

/// An event as intake produces it, before the store gives it an id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NewEvent {
    pub key: EventKey,
    pub conversation: ConversationKey,
    pub trust: Trust,
    pub sender: Actor,
    pub payload: EventPayload,
    /// When it happened at the source (Slack ts, note creation time).
    pub occurred_at: Timestamp,
    /// When standin saw it.
    pub received_at: Timestamp,
}

/// An event as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Event {
    pub id: RowId,
    pub key: EventKey,
    pub conversation: ConversationKey,
    pub trust: Trust,
    pub sender: Actor,
    pub payload: EventPayload,
    pub occurred_at: Timestamp,
    pub received_at: Timestamp,
    pub status: EventStatus,
    /// How many runs failed on this event and put it back.
    pub attempts: u32,
    pub error: Option<String>,
}

impl Event {
    /// Builds the stored form of a new event.
    pub fn from_new(id: RowId, new: NewEvent, status: EventStatus) -> Self {
        Event {
            id,
            key: new.key,
            conversation: new.conversation,
            trust: new.trust,
            sender: new.sender,
            payload: new.payload,
            occurred_at: new.occurred_at,
            received_at: new.received_at,
            status,
            attempts: 0,
            error: None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Conversations and sessions
// ---------------------------------------------------------------------------------------------

/// Which agent CLI ran a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Claude,
}

/// A Claude session that later messages in the same conversation resume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRef {
    pub harness: HarnessKind,
    /// The CLI's session id, passed to `--resume`.
    pub id: String,
    /// The lane the session was started in. A session never changes lanes.
    pub lane: Lane,
    /// Working directory of the session. Resuming must use the same directory.
    pub cwd: PathBuf,
    pub started_at: Timestamp,
    pub last_used_at: Timestamp,
    /// Total cost of all runs in this session.
    pub cost_usd: f64,
    pub runs: u32,
    /// True while everything the session has seen was written by the owner: owner events only,
    /// owner context pieces only, and no checked out repository. Only such a session may use web
    /// and connector reads (`ToolGrant::Owner::outside_reads`). A session stored before this
    /// field existed reads as false.
    #[serde(default)]
    pub owner_only: bool,
}

impl SessionRef {
    /// True when the session must not be resumed: idle for `SESSION_IDLE_LIMIT` or more, or its
    /// cost passed `max_usd`. The next message then starts a fresh session with a new context pack.
    pub fn is_retired(&self, now: Timestamp, max_usd: f64) -> bool {
        let idle = now.signed_duration_since(self.last_used_at);
        let limit = chrono::Duration::from_std(SESSION_IDLE_LIMIT).unwrap_or(chrono::Duration::MAX);
        idle >= limit || self.cost_usd > max_usd
    }
}

/// Scheduling state of a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConversationState {
    /// Nothing waiting.
    Idle,
    /// New events wait until `due_at`.
    Waiting,
    /// A run is in progress.
    Running,
}

/// A conversation as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Conversation {
    pub key: ConversationKey,
    /// The lane for the next run: from the highest trust tier seen, or `Owner` while a promotion
    /// waits or runs.
    pub lane: Lane,
    /// Highest trust tier among the events of this conversation. A promote event does not count.
    pub top_trust: Trust,
    /// Set while a promote event of this conversation waits or runs. The store clears it when
    /// that run ends, so a promotion covers one unit of work.
    pub promoted: bool,
    pub state: ConversationState,
    /// When waiting work may start. `None` unless `state` is `Waiting`.
    pub due_at: Option<Timestamp>,
    pub session: Option<SessionRef>,
    /// The one card for this conversation in the owner's DM, updated in place.
    pub card: Option<MessageRef>,
    pub last_event_at: Timestamp,
    pub created_at: Timestamp,
}

/// What a worker claims from the queue: one conversation and its new events, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkItem {
    pub conversation: Conversation,
    pub events: Vec<Event>,
}

impl WorkItem {
    /// True when the owner promoted this unit of work: it carries a promote event.
    pub fn is_promoted(&self) -> bool {
        self.events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::Promote(_)))
    }
}

// ---------------------------------------------------------------------------------------------
// Model runs
// ---------------------------------------------------------------------------------------------

/// Claude's `--effort` level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    /// The value passed to `--effort`.
    pub fn as_arg(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

/// A model and its effort, from `models.owner` or `models.research`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelSpec {
    /// Model id or alias, for example "claude-opus-5-5".
    pub model: String,
    pub effort: Effort,
}

impl Default for ModelSpec {
    fn default() -> Self {
        ModelSpec {
            model: "claude-opus-5-5".to_owned(),
            effort: Effort::Medium,
        }
    }
}

/// The tools a run may use. Anything not granted is denied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "lane", rename_all = "snake_case")]
pub enum ToolGrant {
    /// Owner lane: the owner's setup loads, the shell is sandboxed to `writable_dir`, and connector
    /// tools are limited to names that read as reads.
    Owner {
        /// Passed to `--allowedTools`: built-in tools plus read-only connector tools.
        allowed_tools: Vec<String>,
        /// Passed to `--disallowedTools`: every connector tool that is not a read.
        disallowed_tools: Vec<String>,
        /// The only directory the sandboxed shell and file edits may write to.
        writable_dir: PathBuf,
        /// Files and folders the run must not read or edit, with any tool. Each becomes a
        /// sandbox read denial and `Read` and `Edit` deny rules.
        deny_read: Vec<PathBuf>,
        /// Folders the shell must not read, apart from `shell_allow_read`. These hold
        /// `writable_dir`, so a permission deny rule, which no allow rule can lift, cannot cover
        /// them; `deny_read` lists their other entries for the file tools instead.
        shell_deny_read: Vec<PathBuf>,
        /// Paths inside `shell_deny_read` the shell may still read: the working directory and
        /// the bare clones its worktree needs.
        shell_allow_read: Vec<PathBuf>,
        /// True when the run may reach outside the machine to read: WebFetch, WebSearch and
        /// read-only connector tools. Only for work whose every event and context piece the owner
        /// wrote.
        outside_reads: bool,
    },
    /// Research lane: no owner settings, no built-in tools, and only the `mcp-read` bridge.
    Research {
        /// The `--mcp-config` file that starts `standin mcp-read` for this run.
        mcp_config: PathBuf,
    },
}

impl ToolGrant {
    pub fn lane(&self) -> Lane {
        match self {
            ToolGrant::Owner { .. } => Lane::Owner,
            ToolGrant::Research { .. } => Lane::Research,
        }
    }
}

/// One headless run, new or resumed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRequest {
    pub run_id: Uuid,
    pub conversation: ConversationKey,
    pub lane: Lane,
    pub model: ModelSpec,
    /// Full prompt for a new session, or only the new messages for a resumed one. Sent on stdin.
    pub prompt: String,
    /// JSON Schema of the required structured output, from `handlers::prompts::run_output_schema`.
    pub output_schema: serde_json::Value,
    pub grant: ToolGrant,
    /// Passed to `--max-budget-usd`.
    pub budget_usd: f64,
    pub cwd: PathBuf,
    /// Session id to `--resume`. `None` starts a new session.
    pub resume: Option<String>,
    /// The run is killed after this long.
    pub timeout: Duration,
}

/// A tool call the model made during a run, from the stream output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCallRecord {
    /// Full tool name, for example "Bash" or "mcp__standin__slack_thread".
    pub name: String,
    pub input: serde_json::Value,
    pub is_error: bool,
}

/// A finished run with structured output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunResult {
    pub run_id: Uuid,
    /// The CLI's session id. Store it to resume later.
    pub session_id: String,
    /// The validated `structured_output` value. Parse it into `RunOutput`.
    pub output: serde_json::Value,
    pub cost_usd: f64,
    pub duration: Duration,
    pub num_turns: u32,
    pub tool_calls: Vec<ToolCallRecord>,
}

/// One entry of a run, kept for quota checks and `budget`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunRecord {
    pub run_id: Uuid,
    pub conversation: ConversationKey,
    pub lane: Lane,
    pub model: String,
    pub session_id: Option<String>,
    pub started_at: Timestamp,
    pub finished_at: Timestamp,
    /// Cost reported by the CLI. Failed runs still count, with the cost they reported or 0.
    pub cost_usd: f64,
    pub ok: bool,
    pub error: Option<String>,
    /// How many bridge calls the run made. Always 0 in the owner lane.
    pub bridge_calls: u32,
}

/// Runs and spend since a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Usage {
    pub runs: u32,
    pub cost_usd: f64,
}

// ---------------------------------------------------------------------------------------------
// Run output: the schema Claude must fill
// ---------------------------------------------------------------------------------------------

/// The structured output of every run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunOutput {
    /// What you found, in two or three sentences, for the owner. Plain text.
    pub summary: String,
    /// The actions you propose. An empty list means nothing needs doing.
    pub proposals: Vec<ProposalDraft>,
}

/// What an action does. Each kind has exactly one executor function.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Answer the owner in the DM with the bot.
    DmOwner,
    /// Reply in an existing Slack thread as the owner.
    SlackReply,
    /// Post a new top-level Slack message as the owner.
    SlackPost,
    /// Post a GitLab comment, or reply inside a discussion.
    GitlabNote,
    /// Approve a merge request at its current head.
    MrApprove,
    /// Push prepared commits to a new or existing `standin/*` branch for an owner request.
    PushStandinBranch,
    /// Push prepared commits to a branch other people review.
    PushReviewBranch,
    /// Open a merge request.
    MrOpen,
    /// Merge a merge request. Always refused.
    MrMerge,
    /// Delete a branch, a note or anything else. Always refused.
    Delete,
    /// Force-push. Always refused.
    ForcePush,
    /// Change project, group or account settings. Always refused.
    ChangeSettings,
}

/// Where an action lands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionTarget {
    /// The owner's DM with the bot.
    OwnerDm,
    /// A Slack conversation. `thread_ts` replies in that thread; `null` posts at the top level.
    Slack {
        channel: String,
        thread_ts: Option<String>,
    },
    /// A merge request. `discussion_id` replies inside that discussion; `null` comments at the top.
    GitlabMr {
        project: String,
        iid: u64,
        discussion_id: Option<String>,
    },
    /// An issue. `discussion_id` replies inside that discussion; `null` comments at the top.
    GitlabIssue {
        project: String,
        iid: u64,
        discussion_id: Option<String>,
    },
    /// A branch of a project.
    GitlabBranch { project: String, branch: String },
}

/// A change you made in the working directory, for push and merge request actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangeSpec {
    /// Project path, for example "group/repo".
    pub project: String,
    /// Branch to push to.
    pub branch: String,
    /// Branch the work is based on and an MR would target.
    pub base_branch: String,
    /// Conventional commit message, for example "fix: handle empty input".
    pub commit_message: String,
    /// Merge request title, for `mr_open`.
    pub mr_title: Option<String>,
    /// Merge request description, for `mr_open`.
    pub mr_description: Option<String>,
}

/// A source behind a claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// The claim, in one short sentence.
    pub claim: String,
    /// Link to the message, MR, file or job that supports it.
    pub url: Option<String>,
    /// Id of the bridge call that returned it, for research lane runs.
    pub call_id: Option<u32>,
}

/// One action you propose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalDraft {
    pub action: ActionKind,
    pub target: ActionTarget,
    /// The exact final text to post, for text actions. Written as the owner would write it.
    pub text: Option<String>,
    /// The prepared change, for push and merge request actions.
    pub change: Option<ChangeSpec>,
    /// How sure you are that this is right and wanted, from 0 to 1.
    pub confidence: f64,
    /// Questions the owner should answer before this goes out. Empty when none.
    pub questions: Vec<String>,
    /// The sources behind each key claim in `text`.
    pub evidence: Vec<Evidence>,
    /// Set to true when you want the owner to look before this goes out, even if policy would not
    /// ask. It can only make the decision stricter.
    pub ask_owner: bool,
}

// ---------------------------------------------------------------------------------------------
// Policy and proposals
// ---------------------------------------------------------------------------------------------

/// What happens to a proposal. Ordered from least to most strict.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecision {
    /// Execute without asking.
    Auto,
    /// Show a card and wait for the owner's tap.
    Ask,
    /// Never execute. Tell the owner.
    Refuse,
}

impl PolicyDecision {
    /// The stricter of two decisions. Used so that model output and doubt can only tighten.
    pub fn stricter(self, other: PolicyDecision) -> PolicyDecision {
        self.max(other)
    }
}

/// A commit prepared in a worktree, ready to push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PreparedChange {
    pub project: ProjectInfo,
    /// The worktree that holds the commit. Removed after execution or rejection.
    pub worktree: PathBuf,
    pub branch: String,
    pub base_branch: String,
    /// The commit to push.
    pub commit_sha: String,
    /// The remote head the commit was built on. `None` when the branch is new.
    /// The push is refused when the remote moved away from it.
    pub base_sha: Option<String>,
    pub commit_message: String,
    /// `git show --stat` of the commit, for the card.
    pub diff_stat: String,
    /// Paths the commit touches.
    pub files: Vec<String>,
}

/// Life cycle of a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    /// Waiting for the owner's tap.
    Pending,
    /// Approved by a tap or by policy. Execution has not finished.
    Approved,
    Executed,
    Failed,
    Rejected,
    /// Policy refused it.
    Refused,
    /// No tap within `CARD_TTL`.
    Expired,
    /// A newer version replaced it.
    Superseded,
}

/// A proposal ready to store, after policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NewProposal {
    pub conversation: ConversationKey,
    pub run_id: Uuid,
    /// Events this proposal answers.
    pub event_ids: Vec<RowId>,
    pub lane: Lane,
    /// The person whose message started the work.
    pub requested_by: Actor,
    pub trust: Trust,
    pub draft: ProposalDraft,
    pub prepared: Option<PreparedChange>,
    pub decision: PolicyDecision,
    /// The policy's reason, shown on the card and in the audit log.
    pub reason: String,
    /// 1 for the first card of a conversation, then counting up with each follow-up.
    pub version: u32,
    pub expires_at: Timestamp,
}

/// A stored proposal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Proposal {
    pub id: RowId,
    pub conversation: ConversationKey,
    pub run_id: Uuid,
    pub event_ids: Vec<RowId>,
    pub lane: Lane,
    pub requested_by: Actor,
    pub trust: Trust,
    pub draft: ProposalDraft,
    pub prepared: Option<PreparedChange>,
    pub decision: PolicyDecision,
    pub reason: String,
    pub version: u32,
    pub status: ProposalStatus,
    /// Result text on success, error text on failure.
    pub result: Option<String>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

/// Who let an action go out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Approver {
    /// The owner tapped Approve. Verified user and team id.
    OwnerTap { user_id: String },
    /// Policy said `auto`.
    Policy,
}

// ---------------------------------------------------------------------------------------------
// Cards
// ---------------------------------------------------------------------------------------------

/// The buttons on a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CardButton {
    Approve,
    Edit,
    Reject,
    /// Shown only when the run had open questions.
    Answer,
}

/// The state a card shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum CardState {
    /// Buttons visible.
    Pending,
    /// Approved, executing.
    Working,
    /// Done, with the result text.
    Done(String),
    /// Failed, with the error text.
    Failed(String),
    Rejected,
    Expired,
    /// A later run replaced it, or withdrew it by asking nothing.
    Withdrawn,
    /// Policy refused it, with the reason.
    Refused(String),
    /// A follow-up run is preparing a new version.
    Revising,
}

/// Everything a card shows. Built by the daemon, drawn by `slack::cards`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CardView {
    pub proposal_id: RowId,
    pub version: u32,
    pub action: ActionKind,
    /// One line headline.
    pub title: String,
    /// Where it goes, in words, for example "#team-infra thread" or "MR group/repo!12".
    pub destination: String,
    /// Link to the destination, when there is one.
    pub destination_url: Option<String>,
    pub requested_by: Actor,
    pub trust: Trust,
    /// The exact final text. Empty for actions without text.
    pub text: String,
    /// Diff stat for push actions.
    pub diff_stat: Option<String>,
    pub evidence: Vec<Evidence>,
    pub questions: Vec<String>,
    pub confidence: f64,
    pub state: CardState,
    pub expires_at: Timestamp,
}

/// A button tap, parsed from an interactivity payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CardAction {
    pub button: CardButton,
    pub proposal_id: RowId,
    /// Version the card showed. A tap on an old version is ignored.
    pub version: u32,
    pub user_id: String,
    pub team_id: String,
    pub channel: String,
    pub message_ts: String,
    /// Needed to open the Edit or Answer modal.
    pub trigger_id: String,
}

/// What a modal submission carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionKind {
    /// Replaced text. Shown on a new card version; still needs a tap.
    Edit,
    /// Answers to open questions. Starts a follow-up in the same session.
    Answer,
}

/// A submitted Edit or Answer modal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CardSubmission {
    pub kind: SubmissionKind,
    pub proposal_id: RowId,
    pub version: u32,
    pub text: String,
    pub user_id: String,
    pub team_id: String,
}

// ---------------------------------------------------------------------------------------------
// Bridge reads
// ---------------------------------------------------------------------------------------------

/// The tools the `mcp-read` bridge offers to research lane runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BridgeTool {
    SlackSearch,
    SlackThread,
    SlackChannelHistory,
    GitlabSearchMrs,
    GitlabMr,
    GitlabMrDiscussions,
    GitlabFile,
    GitlabJobLog,
}

impl BridgeTool {
    pub const ALL: [BridgeTool; 8] = [
        BridgeTool::SlackSearch,
        BridgeTool::SlackThread,
        BridgeTool::SlackChannelHistory,
        BridgeTool::GitlabSearchMrs,
        BridgeTool::GitlabMr,
        BridgeTool::GitlabMrDiscussions,
        BridgeTool::GitlabFile,
        BridgeTool::GitlabJobLog,
    ];

    /// The MCP tool name, as the bridge lists it.
    pub fn name(self) -> &'static str {
        match self {
            BridgeTool::SlackSearch => "slack_search",
            BridgeTool::SlackThread => "slack_thread",
            BridgeTool::SlackChannelHistory => "slack_channel_history",
            BridgeTool::GitlabSearchMrs => "gitlab_search_mrs",
            BridgeTool::GitlabMr => "gitlab_mr",
            BridgeTool::GitlabMrDiscussions => "gitlab_mr_discussions",
            BridgeTool::GitlabFile => "gitlab_file",
            BridgeTool::GitlabJobLog => "gitlab_job_log",
        }
    }

    pub fn from_name(name: &str) -> Option<BridgeTool> {
        BridgeTool::ALL.into_iter().find(|t| t.name() == name)
    }
}

/// One read call with its arguments. The daemon serves each from a fixed table of read-only APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "tool", content = "args", rename_all = "snake_case")]
pub enum ReadRequest {
    SlackSearch {
        query: String,
        count: Option<u32>,
    },
    SlackThread {
        channel: String,
        thread_ts: String,
    },
    SlackChannelHistory {
        channel: String,
        before_ts: Option<String>,
        limit: Option<u32>,
    },
    GitlabSearchMrs {
        query: String,
        project: Option<String>,
    },
    GitlabMr {
        project: String,
        iid: u64,
    },
    GitlabMrDiscussions {
        project: String,
        iid: u64,
    },
    GitlabFile {
        project: String,
        path: String,
        git_ref: Option<String>,
    },
    GitlabJobLog {
        project: String,
        job_id: u64,
    },
}

impl ReadRequest {
    pub fn tool(&self) -> BridgeTool {
        match self {
            ReadRequest::SlackSearch { .. } => BridgeTool::SlackSearch,
            ReadRequest::SlackThread { .. } => BridgeTool::SlackThread,
            ReadRequest::SlackChannelHistory { .. } => BridgeTool::SlackChannelHistory,
            ReadRequest::GitlabSearchMrs { .. } => BridgeTool::GitlabSearchMrs,
            ReadRequest::GitlabMr { .. } => BridgeTool::GitlabMr,
            ReadRequest::GitlabMrDiscussions { .. } => BridgeTool::GitlabMrDiscussions,
            ReadRequest::GitlabFile { .. } => BridgeTool::GitlabFile,
            ReadRequest::GitlabJobLog { .. } => BridgeTool::GitlabJobLog,
        }
    }
}

/// The answer to one read call, as text for the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadResponse {
    /// Id in the run's evidence ledger. The model cites it in `Evidence::call_id`.
    pub call_id: u32,
    pub text: String,
    /// True when `text` was cut to the size limit.
    pub truncated: bool,
    /// Links to what was read, for evidence on cards.
    pub urls: Vec<String>,
}

/// One entry of a run's evidence ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadCall {
    pub call_id: u32,
    pub run_id: Uuid,
    pub request: ReadRequest,
    pub ok: bool,
    /// Error text when `ok` is false.
    pub error: Option<String>,
    pub bytes: usize,
    pub urls: Vec<String>,
    pub at: Timestamp,
}

// ---------------------------------------------------------------------------------------------
// Audit and pause
// ---------------------------------------------------------------------------------------------

/// How an action ended, for the audit table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Executed,
    Failed,
    Refused,
    /// Live state changed, so the executor did not act.
    Stale,
}

/// One row of the append-only audit table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AuditEntry {
    pub at: Timestamp,
    pub proposal_id: Option<RowId>,
    pub action: ActionKind,
    /// Where it went, in words.
    pub target: String,
    pub approver: Approver,
    pub outcome: AuditOutcome,
    /// Result or error text.
    pub detail: String,
}

/// Why standin is paused. Any one of them stops all new runs and actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum PauseReason {
    /// `pause` in the DM, `standin pause`, or the menu bar switch.
    Owner,
    /// A `PAUSE` file exists in the state directory.
    PauseFile,
    /// `limits.daily_usd` reached.
    DailyBudget { spent_usd: f64, cap_usd: f64 },
    /// `limits.runs_per_day` reached.
    DailyRuns { runs: u32, cap: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_keys_round_trip() {
        let keys = [
            ConversationKey::SlackThread {
                channel: "C1".into(),
                thread_ts: "1700000000.000100".into(),
            },
            ConversationKey::OwnerDm {
                channel: "D1".into(),
                opened_ts: "1700000000.000200".into(),
            },
            ConversationKey::MergeRequest {
                project: "group/sub/repo".into(),
                iid: 12,
            },
            ConversationKey::Issue {
                project: "group/repo".into(),
                iid: 3,
            },
        ];
        for key in keys {
            let text = key.to_string();
            assert_eq!(text.parse::<ConversationKey>().unwrap(), key, "{text}");
            let json = serde_json::to_string(&key).unwrap();
            assert_eq!(serde_json::from_str::<ConversationKey>(&json).unwrap(), key);
        }
        assert_eq!(
            ConversationKey::MergeRequest {
                project: "g/r".into(),
                iid: 7
            }
            .to_string(),
            "gitlab:g/r!7"
        );
    }

    #[test]
    fn bad_conversation_keys_are_rejected() {
        for bad in [
            "",
            "slack:",
            "slack:C1",
            "slack:C1:1:2",
            "dm::1",
            "gitlab:g/r",
            "gitlab:g/r!x",
            "gitlab:!3",
            "gitlab:g!r#3",
            "other:1",
        ] {
            assert!(bad.parse::<ConversationKey>().is_err(), "{bad}");
        }
    }

    #[test]
    fn decisions_only_get_stricter() {
        use PolicyDecision::*;
        assert_eq!(Auto.stricter(Ask), Ask);
        assert_eq!(Ask.stricter(Auto), Ask);
        assert_eq!(Ask.stricter(Refuse), Refuse);
        assert_eq!(Refuse.stricter(Auto), Refuse);
    }

    #[test]
    fn trust_picks_lane_and_priority() {
        assert_eq!(Trust::Owner.lane(), Lane::Owner);
        assert_eq!(Trust::Trusted.lane(), Lane::Research);
        assert_eq!(Trust::Other.lane(), Lane::Research);
        assert!(Trust::Owner.priority() < Trust::Trusted.priority());
        assert!(Trust::Trusted.priority() < Trust::Other.priority());
    }

    #[test]
    fn sessions_retire_on_idle_or_cost() {
        let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let session = SessionRef {
            harness: HarnessKind::Claude,
            id: "s".into(),
            lane: Lane::Owner,
            cwd: PathBuf::from("/tmp/x"),
            started_at: start,
            last_used_at: start,
            cost_usd: 1.0,
            runs: 1,
            owner_only: true,
        };
        assert!(!session.is_retired(start + chrono::Duration::hours(23), 5.0));
        assert!(session.is_retired(start + chrono::Duration::hours(24), 5.0));
        assert!(session.is_retired(start, 0.5));
    }

    #[test]
    fn bridge_tool_names_round_trip() {
        for tool in BridgeTool::ALL {
            assert_eq!(BridgeTool::from_name(tool.name()), Some(tool));
        }
        assert_eq!(BridgeTool::from_name("slack_post"), None);
    }

    #[test]
    fn run_output_schema_generates() {
        let schema = schemars::schema_for!(RunOutput);
        let json = serde_json::to_value(&schema).unwrap();
        assert!(json["properties"]["proposals"].is_object());
    }

    #[test]
    fn event_payload_reports_kind_and_source() {
        let dm = EventPayload::OwnerDm(OwnerDm {
            channel: "D1".into(),
            ts: "1.2".into(),
            text: "status".into(),
            command: Some(OwnerCommand::Status),
        });
        assert_eq!(dm.kind(), EventKind::OwnerDm);
        assert_eq!(dm.source(), Source::Slack);
        assert_eq!(EventKey::slack("C1", "1.2").0, "slack:C1:1.2");
        assert_eq!(EventKey::todo(9).0, "todo:9");
    }
}
