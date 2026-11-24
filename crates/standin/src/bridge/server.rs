//! The daemon side of the bridge: the Unix socket server and the read table.
//!
//! Owner: the harness and bridge engineer.
//! Implements `traits::ReadTable` with `DaemonReadTable`. Consumes `traits::SlackApi` and
//! `traits::GitlabApi` for the reads.
//!
//! Rules:
//! - The socket lives in the state directory with mode 0600; a stale socket file is removed at
//!   startup. A connection from another user id is closed at once.
//! - Every request carries a run token. Unknown tokens get `ReadError::UnknownRun`.
//! - The table is fixed: one read-only API call per `ReadRequest` variant. Nothing can write.
//! - GitLab reads outside `gitlab.projects` are refused. A numeric project id is looked up first,
//!   so it cannot get around the prefixes. Slack reads use the owner token, so they see exactly
//!   what the owner can see.
//! - Each run may make at most `MAX_CALLS_PER_RUN` calls.
//! - Every call within that limit, failed or not, lands in the run's ledger with a `call_id` the
//!   model cites. Calls past the limit are refused without an entry, so a looping model cannot
//!   grow the ledger.
//! - Results are rendered as plain text with names resolved and cut to `MAX_RESULT_BYTES`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use regex::Regex;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use uuid::Uuid;

use super::{BridgeReply, BridgeRequest, CappedLine, MAX_LINE_BYTES, MAX_RESULT_BYTES};
use crate::model::{
    ChangedFile, Discussion, MrRef, ReadCall, ReadRequest, ReadResponse, SlackMessage,
};
use crate::traits::{Clock, GitlabApi, LocalFuture, ReadError, ReadTable, SlackApi};

/// The most calls one run may make.
pub const MAX_CALLS_PER_RUN: usize = 60;
/// A connection that sends nothing for this long is closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Default and largest number of Slack search matches.
const SEARCH_DEFAULT: u32 = 20;
const SEARCH_MAX: u32 = 50;
/// Default and largest number of channel history messages.
const HISTORY_DEFAULT: u32 = 30;
const HISTORY_MAX: u32 = 100;
/// Messages read from one thread.
const THREAD_LIMIT: u32 = 200;
/// Distinct user mentions resolved to names in one result.
const MAX_NAMES: usize = 50;

static MENTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<@([UW][A-Z0-9]+)(?:\|[^>]*)?>").expect("valid regex"));

/// The ledger of one open run.
#[derive(Debug, Clone, Default)]
pub struct RunLedger {
    pub run_id: Option<Uuid>,
    pub calls: Vec<ReadCall>,
    /// Calls started so far. Ids are handed out from it, so calls that run at the same time
    /// still get distinct ids.
    pub started: u32,
}

/// The fixed table of read-only calls.
pub struct DaemonReadTable {
    slack: Rc<dyn SlackApi>,
    /// `None` when GitLab is turned off; GitLab tools are then refused.
    gitlab: Option<Rc<dyn GitlabApi>>,
    clock: Rc<dyn Clock>,
    project_prefixes: Vec<String>,
    /// Open runs by token.
    runs: RefCell<HashMap<String, RunLedger>>,
}

/// A served read before it gets its ledger id.
struct Served {
    text: String,
    urls: Vec<String>,
}

impl DaemonReadTable {
    pub fn new(
        slack: Rc<dyn SlackApi>,
        gitlab: Option<Rc<dyn GitlabApi>>,
        clock: Rc<dyn Clock>,
        project_prefixes: Vec<String>,
    ) -> DaemonReadTable {
        DaemonReadTable {
            slack,
            gitlab,
            clock,
            project_prefixes,
            runs: RefCell::new(HashMap::new()),
        }
    }

    fn gitlab(&self) -> Result<&dyn GitlabApi, ReadError> {
        self.gitlab
            .as_deref()
            .ok_or_else(|| ReadError::Refused("GitLab is not configured".into()))
    }

    /// True when a project path is inside `gitlab.projects`. An empty list allows every project.
    fn path_allowed(&self, path: &str) -> bool {
        if self.project_prefixes.is_empty() {
            return true;
        }
        let path = path.trim_matches('/').to_lowercase();
        self.project_prefixes.iter().any(|prefix| {
            let prefix = prefix.trim_matches('/').to_lowercase();
            !prefix.is_empty() && (path == prefix || path.starts_with(&format!("{prefix}/")))
        })
    }

    /// Refuses a project outside `gitlab.projects`. A numeric id is resolved to its path first.
    async fn check_project(&self, project: &str) -> Result<(), ReadError> {
        if self.project_prefixes.is_empty() {
            return Ok(());
        }
        let path = if project.bytes().all(|b| b.is_ascii_digit()) {
            self.gitlab()?.project(project).await?.path
        } else {
            project.to_owned()
        };
        if self.path_allowed(&path) {
            Ok(())
        } else {
            Err(ReadError::Refused(format!(
                "project {path} is outside the projects standin may read"
            )))
        }
    }

    /// Display names for the authors and mentions in some messages. Lookups that fail keep the id.
    async fn names(&self, messages: &[SlackMessage]) -> HashMap<String, String> {
        let mut ids: Vec<String> = Vec::new();
        for message in messages {
            let mentioned = MENTION_RE
                .captures_iter(&message.text)
                .filter_map(|c| c.get(1).map(|m| m.as_str().to_owned()));
            for id in message.user.iter().cloned().chain(mentioned) {
                if !ids.contains(&id) && ids.len() < MAX_NAMES {
                    ids.push(id);
                }
            }
        }
        let mut names = HashMap::new();
        for id in ids {
            let name = match self.slack.user_name(&id).await {
                Ok(name) if !name.trim().is_empty() => name,
                _ => id.clone(),
            };
            names.insert(id, name);
        }
        names
    }

    async fn render_messages(&self, messages: &[SlackMessage], with_channel: bool) -> String {
        let names = self.names(messages).await;
        let mut channels: HashMap<String, String> = HashMap::new();
        let mut out = String::new();
        for message in messages {
            let author = match (&message.user, &message.bot_id) {
                (Some(user), _) => names.get(user).cloned().unwrap_or_else(|| user.clone()),
                (None, Some(bot)) => format!("bot {bot}"),
                (None, None) => "unknown".to_owned(),
            };
            let text = MENTION_RE.replace_all(&message.text, |c: &regex::Captures<'_>| {
                let id = &c[1];
                format!("@{}", names.get(id).map(String::as_str).unwrap_or(id))
            });
            out.push_str(&format!("--- {author} at ts {}", message.ts));
            if with_channel {
                if !channels.contains_key(&message.channel) {
                    let name = self
                        .slack
                        .channel_name(&message.channel)
                        .await
                        .unwrap_or_default();
                    channels.insert(message.channel.clone(), name);
                }
                let name = &channels[&message.channel];
                if name.is_empty() {
                    out.push_str(&format!(" in {}", message.channel));
                } else {
                    out.push_str(&format!(" in {name} ({})", message.channel));
                }
            }
            if let Some(thread) = message.thread_ts.as_deref().filter(|t| *t != message.ts) {
                out.push_str(&format!(", reply in thread {thread}"));
            }
            if let Some(link) = &message.permalink {
                out.push_str(&format!("\n{link}"));
            }
            out.push('\n');
            out.push_str(text.trim());
            out.push_str("\n\n");
        }
        if out.is_empty() {
            out.push_str("No messages.\n");
        }
        out
    }

    /// Serves one request against the APIs, without ledger bookkeeping.
    async fn serve(&self, request: &ReadRequest) -> Result<ReadResponse, ReadError> {
        let served = self.serve_text(request).await?;
        Ok(ReadResponse {
            call_id: 0,
            text: served.text,
            truncated: false,
            urls: served.urls,
        })
    }

    async fn serve_text(&self, request: &ReadRequest) -> Result<Served, ReadError> {
        match request {
            ReadRequest::SlackSearch { query, count } => {
                let count = count.unwrap_or(SEARCH_DEFAULT).clamp(1, SEARCH_MAX) as usize;
                let page = self.slack.search_messages(query, 1).await?;
                let messages: Vec<SlackMessage> = page.messages.into_iter().take(count).collect();
                let urls = messages
                    .iter()
                    .filter_map(|m| m.permalink.clone())
                    .collect();
                let mut text = format!(
                    "{} matches for {query:?} (page 1 of {}), newest first.\n\n",
                    messages.len(),
                    page.pages
                );
                text.push_str(&self.render_messages(&messages, true).await);
                Ok(Served { text, urls })
            }
            ReadRequest::SlackThread { channel, thread_ts } => {
                let messages = self.slack.thread(channel, thread_ts, THREAD_LIMIT).await?;
                let link = self.slack.permalink(channel, thread_ts).await.ok();
                let mut text = format!("Thread {thread_ts} in {channel}");
                if let Some(link) = &link {
                    text.push_str(&format!(": {link}"));
                }
                text.push_str(&format!(", {} messages, oldest first.\n\n", messages.len()));
                text.push_str(&self.render_messages(&messages, false).await);
                Ok(Served {
                    text,
                    urls: link.into_iter().collect(),
                })
            }
            ReadRequest::SlackChannelHistory {
                channel,
                before_ts,
                limit,
            } => {
                let limit = limit.unwrap_or(HISTORY_DEFAULT).clamp(1, HISTORY_MAX);
                let messages = self
                    .slack
                    .history(channel, before_ts.as_deref(), limit)
                    .await?;
                let mut text = format!(
                    "{} messages of {channel}, oldest first.\n\n",
                    messages.len()
                );
                text.push_str(&self.render_messages(&messages, false).await);
                Ok(Served {
                    text,
                    urls: Vec::new(),
                })
            }
            ReadRequest::GitlabSearchMrs { query, project } => {
                let gitlab = self.gitlab()?;
                if let Some(project) = project {
                    self.check_project(project).await?;
                }
                let found = gitlab.search_mrs(query, project.as_deref()).await?;
                let total = found.len();
                let mrs: Vec<MrRef> = found
                    .into_iter()
                    .filter(|mr| self.path_allowed(&mr.project_path))
                    .collect();
                let mut text = format!("{} merge requests match {query:?}", mrs.len());
                if mrs.len() < total {
                    text.push_str(&format!(
                        " ({} more are outside the projects standin may read)",
                        total - mrs.len()
                    ));
                }
                text.push_str(".\n\n");
                for mr in &mrs {
                    text.push_str(&format!(
                        "- {}!{} {} [{}] by {}, updated {}\n  {}\n",
                        mr.project_path,
                        mr.iid,
                        mr.title,
                        mr_state(mr),
                        mr.author,
                        mr.updated_at.to_rfc3339(),
                        mr.web_url
                    ));
                }
                let urls = mrs.iter().map(|mr| mr.web_url.clone()).collect();
                Ok(Served { text, urls })
            }
            ReadRequest::GitlabMr { project, iid } => {
                let gitlab = self.gitlab()?;
                self.check_project(project).await?;
                let mr = gitlab.mr(project, *iid).await?;
                // A numeric id passed the check by its path; the MR must agree.
                if !self.path_allowed(&mr.project_path) {
                    return Err(ReadError::Refused(format!(
                        "project {} is outside the projects standin may read",
                        mr.project_path
                    )));
                }
                let changes = gitlab.mr_changes(project, *iid).await?;
                let pipeline = gitlab.head_pipeline(project, *iid).await.ok().flatten();
                let mut text = format!(
                    "{}!{} {}\nState: {}\nAuthor: {}\nBranches: {} -> {}{}\nHead commit: {}\n",
                    mr.project_path,
                    mr.iid,
                    mr.title,
                    mr_state(&mr),
                    mr.author,
                    mr.source_branch,
                    mr.target_branch,
                    if mr.from_fork { " (from a fork)" } else { "" },
                    mr.head_sha,
                );
                if let Some(pipeline) = &pipeline {
                    text.push_str(&format!(
                        "Head pipeline: {} {} at {}\n",
                        pipeline.id, pipeline.status, pipeline.web_url
                    ));
                }
                text.push_str(&format!("Link: {}\n", mr.web_url));
                text.push_str(&render_changes(&changes));
                let mut urls = vec![mr.web_url.clone()];
                urls.extend(pipeline.map(|p| p.web_url));
                Ok(Served { text, urls })
            }
            ReadRequest::GitlabMrDiscussions { project, iid } => {
                let gitlab = self.gitlab()?;
                self.check_project(project).await?;
                let discussions = gitlab.mr_discussions(project, *iid).await?;
                let text = render_discussions(project, *iid, &discussions);
                Ok(Served {
                    text,
                    urls: Vec::new(),
                })
            }
            ReadRequest::GitlabFile {
                project,
                path,
                git_ref,
            } => {
                let gitlab = self.gitlab()?;
                self.check_project(project).await?;
                let body = gitlab.file(project, path, git_ref.as_deref()).await?;
                let at = git_ref.as_deref().unwrap_or("the default branch");
                Ok(Served {
                    text: format!("{project}: {path} at {at}\n\n{body}"),
                    urls: Vec::new(),
                })
            }
            ReadRequest::GitlabJobLog { project, job_id } => {
                let gitlab = self.gitlab()?;
                self.check_project(project).await?;
                let log = gitlab
                    .job_log_tail(project, *job_id, MAX_RESULT_BYTES)
                    .await?;
                Ok(Served {
                    text: format!("End of the log of job {job_id} in {project}:\n\n{log}"),
                    urls: Vec::new(),
                })
            }
        }
    }
}

fn mr_state(mr: &MrRef) -> &'static str {
    match (mr.open, mr.draft) {
        (true, true) => "open, draft",
        (true, false) => "open",
        (false, _) => "merged or closed",
    }
}

fn render_changes(changes: &[ChangedFile]) -> String {
    let mut text = format!("\nChanged files ({}):\n", changes.len());
    for file in changes {
        let how = if file.new_file {
            " (new)".to_owned()
        } else if file.deleted {
            " (deleted)".to_owned()
        } else if file.renamed {
            format!(" (renamed from {})", file.old_path)
        } else {
            String::new()
        };
        text.push_str(&format!("- {}{how}\n", file.new_path));
    }
    text.push_str("\nDiffs:\n");
    for file in changes {
        match &file.diff {
            Some(diff) => text.push_str(&format!("\n--- {}\n{diff}\n", file.new_path)),
            None => text.push_str(&format!(
                "\n--- {}: diff too large to show\n",
                file.new_path
            )),
        }
    }
    text
}

fn render_discussions(project: &str, iid: u64, discussions: &[Discussion]) -> String {
    let mut text = format!("Discussions of {project}!{iid}, oldest first.\n");
    let mut shown = 0;
    for discussion in discussions {
        let notes: Vec<_> = discussion.notes.iter().filter(|n| !n.system).collect();
        if notes.is_empty() {
            continue;
        }
        shown += 1;
        let state = match (discussion.resolvable, discussion.resolved) {
            (true, true) => "resolved",
            (true, false) => "unresolved",
            (false, _) => "comment",
        };
        text.push_str(&format!("\n=== discussion {} ({state})\n", discussion.id));
        for note in notes {
            let author = if note.author.name.is_empty() {
                note.author.id.clone()
            } else {
                format!("{} ({})", note.author.name, note.author.id)
            };
            let place = match (&note.file, note.line) {
                (Some(file), Some(line)) => format!(" on {file}:{line}"),
                (Some(file), None) => format!(" on {file}"),
                _ => String::new(),
            };
            text.push_str(&format!(
                "--- note {} by {author}{place} at {}\n{}\n",
                note.id,
                note.created_at.to_rfc3339(),
                note.body.trim()
            ));
        }
    }
    if shown == 0 {
        text.push_str("\nNo discussions.\n");
    }
    text
}

/// A fresh run token: 244 random bits from two v4 UUIDs, as 64 hex characters.
fn new_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

impl ReadTable for DaemonReadTable {
    fn open_run(&self, run_id: Uuid) -> String {
        let mut runs = self.runs.borrow_mut();
        // A run has one token: opening it again replaces the old one.
        runs.retain(|_, ledger| ledger.run_id != Some(run_id));
        let token = new_token();
        runs.insert(
            token.clone(),
            RunLedger {
                run_id: Some(run_id),
                ..RunLedger::default()
            },
        );
        token
    }

    fn close_run(&self, run_id: Uuid) -> Vec<ReadCall> {
        let mut runs = self.runs.borrow_mut();
        let Some(token) = runs
            .iter()
            .find(|(_, ledger)| ledger.run_id == Some(run_id))
            .map(|(token, _)| token.clone())
        else {
            return Vec::new();
        };
        let mut calls = runs.remove(&token).map(|l| l.calls).unwrap_or_default();
        calls.sort_by_key(|call| call.call_id);
        calls
    }

    fn call<'a>(
        &'a self,
        token: &'a str,
        request: ReadRequest,
    ) -> LocalFuture<'a, Result<ReadResponse, ReadError>> {
        Box::pin(async move {
            // Take an id before the await, and never hold the borrow across it.
            let (run_id, call_id) = {
                let mut runs = self.runs.borrow_mut();
                let ledger = runs.get_mut(token).ok_or(ReadError::UnknownRun)?;
                if ledger.started as usize >= MAX_CALLS_PER_RUN {
                    return Err(ReadError::TooManyCalls);
                }
                ledger.started += 1;
                (ledger.run_id.unwrap_or_default(), ledger.started)
            };

            let outcome = self.serve(&request).await.map(|response| {
                let (text, truncated) = super::cut_to(response.text, MAX_RESULT_BYTES);
                ReadResponse {
                    call_id,
                    text,
                    truncated,
                    urls: response.urls,
                }
            });

            let entry = ReadCall {
                call_id,
                run_id,
                request,
                ok: outcome.is_ok(),
                error: outcome.as_ref().err().map(ToString::to_string),
                bytes: outcome.as_ref().map(|r| r.text.len()).unwrap_or(0),
                urls: outcome.as_ref().map(|r| r.urls.clone()).unwrap_or_default(),
                at: self.clock.now(),
            };
            let mut runs = self.runs.borrow_mut();
            match runs.get_mut(token) {
                Some(ledger) => ledger.calls.push(entry),
                // The run was closed while the call was in flight: its ledger is gone, so the
                // result must not reach the model as evidence.
                None => return Err(ReadError::UnknownRun),
            }
            outcome
        })
    }
}

/// Binds the socket at `path` with mode 0600, removing a stale file first. Anything at `path` that
/// is not a socket is left alone and reported.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// The user id that owns the socket file, which is the daemon's own user.
fn socket_owner(listener: &UnixListener) -> Option<u32> {
    let addr = listener.local_addr().ok()?;
    let path = addr.as_pathname()?;
    std::fs::metadata(path).ok().map(|m| m.uid())
}

/// Accepts connections until `shutdown` turns true and serves each line with `table`.
/// Connections are served concurrently inside this future, so no task set is needed, and they
/// all end when it returns.
pub async fn serve(
    listener: UnixListener,
    table: Rc<dyn ReadTable>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let owner = socket_owner(&listener);
    let mut connections = FuturesUnordered::new();
    if *shutdown.borrow() {
        return Ok(());
    }
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let peer = stream.peer_cred().ok().map(|c| c.uid());
                    if owner.is_some() && peer != owner {
                        tracing::warn!(?peer, "bridge: refused a connection from another user");
                        continue;
                    }
                    connections.push(serve_connection(stream, Rc::clone(&table)));
                }
                Err(err) => {
                    // For example too many open files. Back off instead of spinning.
                    tracing::warn!(%err, "bridge: accept failed");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            },
            Some(()) = connections.next(), if !connections.is_empty() => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

/// Serves one connection: one reply line per request line, in order.
async fn serve_connection(stream: UnixStream, table: Rc<dyn ReadTable>) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let line = match tokio::time::timeout(
            IDLE_TIMEOUT,
            super::read_capped_line(&mut reader, MAX_LINE_BYTES),
        )
        .await
        {
            Ok(Ok(CappedLine::Line(line))) => line,
            Ok(Ok(CappedLine::TooLong)) => {
                let reply = encode(&BridgeReply::Error {
                    message: format!("request longer than {MAX_LINE_BYTES} bytes"),
                });
                let _ = write_line(&mut write, &reply).await;
                return;
            }
            // End of stream, a read error, or an idle connection.
            _ => return,
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle_line(table.as_ref(), &line).await;
        if write_line(&mut write, &reply).await.is_err() {
            return;
        }
    }
}

async fn write_line(
    write: &mut tokio::net::unix::OwnedWriteHalf,
    line: &str,
) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    match tokio::time::timeout(IDLE_TIMEOUT, write.write_all(&bytes)).await {
        Ok(result) => result,
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

fn encode(reply: &BridgeReply) -> String {
    serde_json::to_string(reply).unwrap_or_else(|_| {
        r#"{"status":"error","message":"the reply could not be encoded"}"#.to_owned()
    })
}

/// Handles one request line and returns the reply line. Never panics on bad input.
pub async fn handle_line(table: &dyn ReadTable, line: &str) -> String {
    let reply = match serde_json::from_str::<BridgeRequest>(line.trim()) {
        Err(err) => BridgeReply::Error {
            message: format!("invalid request: {err}"),
        },
        Ok(request) => match table.call(&request.token, request.request).await {
            Ok(response) => BridgeReply::Ok { response },
            Err(err) => BridgeReply::Error {
                message: err.to_string(),
            },
        },
    };
    encode(&reply)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use chrono::TimeZone as _;
    use tokio::sync::Notify;

    use super::*;
    use crate::bridge::client::{ClientSettings, Forward as _, SocketForward};
    use crate::model::{Actor, GitlabTodo, Note, NoteTarget, Pipeline, ProjectInfo, Timestamp};
    use crate::traits::{
        ApiError, GitlabUser, ManualClock, NewMergeRequest, OutgoingMessage, SearchPage, SlackAuth,
        SlackIdentity,
    };

    #[test]
    fn call_limit_is_positive() {
        const { assert!(MAX_CALLS_PER_RUN > 0) };
    }

    fn at() -> Timestamp {
        chrono::Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
    }

    fn message(channel: &str, ts: &str, user: &str, text: &str) -> SlackMessage {
        SlackMessage {
            channel: channel.into(),
            ts: ts.into(),
            thread_ts: None,
            user: Some(user.into()),
            bot_id: None,
            team: None,
            subtype: None,
            channel_type: None,
            text: text.into(),
            permalink: Some(format!("https://s.example/{channel}/{ts}")),
        }
    }

    fn mr(project: &str, iid: u64) -> MrRef {
        MrRef {
            project_id: 42,
            project_path: project.into(),
            iid,
            title: format!("MR {iid}"),
            web_url: format!("https://g.example/{project}/-/merge_requests/{iid}"),
            source_branch: "feature".into(),
            target_branch: "main".into(),
            head_sha: "abc123".into(),
            author: "alice".into(),
            ssh_url: String::new(),
            from_fork: false,
            open: true,
            draft: false,
            updated_at: at(),
        }
    }

    /// Slack fake: answers reads from fixed data and logs every call.
    #[derive(Default)]
    struct FakeSlack {
        calls: RefCell<Vec<String>>,
        /// When set, `search_messages` waits for it before answering.
        gate: Option<Rc<Notify>>,
    }

    fn unsupported<T>() -> Result<T, ApiError> {
        Err(ApiError::NotFound("not in the fake".into()))
    }

    impl SlackApi for FakeSlack {
        fn auth_test(&self, _: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn open_dm<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn post_message<'a>(
            &'a self,
            _: SlackIdentity,
            _: &'a OutgoingMessage,
        ) -> LocalFuture<'a, Result<crate::model::MessageRef, ApiError>> {
            self.calls.borrow_mut().push("post_message".into());
            Box::pin(async { unsupported() })
        }
        fn update_message<'a>(
            &'a self,
            _: &'a crate::model::MessageRef,
            _: &'a str,
            _: Option<&'a serde_json::Value>,
        ) -> LocalFuture<'a, Result<(), ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn open_view<'a>(
            &'a self,
            _: &'a str,
            _: &'a serde_json::Value,
        ) -> LocalFuture<'a, Result<(), ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn search_messages<'a>(
            &'a self,
            query: &'a str,
            page: u32,
        ) -> LocalFuture<'a, Result<SearchPage, ApiError>> {
            self.calls
                .borrow_mut()
                .push(format!("search {query} {page}"));
            let gate = self.gate.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                if query == "boom" {
                    return Err(ApiError::Slack("ratelimited".into()));
                }
                Ok(SearchPage {
                    messages: (0..30)
                        .map(|i| message("C1", &format!("{i}.0"), "U1", &format!("hit {i}")))
                        .collect(),
                    page: 1,
                    pages: 3,
                })
            })
        }
        fn thread<'a>(
            &'a self,
            channel: &'a str,
            thread_ts: &'a str,
            limit: u32,
        ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
            self.calls
                .borrow_mut()
                .push(format!("thread {channel} {thread_ts} {limit}"));
            Box::pin(async move {
                let mut reply = message(channel, "2.0", "U2", "thanks <@U1|alice>");
                reply.thread_ts = Some(thread_ts.into());
                Ok(vec![
                    message(channel, thread_ts, "U1", "is <@U2> around? <@U9>"),
                    reply,
                ])
            })
        }
        fn history<'a>(
            &'a self,
            channel: &'a str,
            before_ts: Option<&'a str>,
            limit: u32,
        ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
            self.calls
                .borrow_mut()
                .push(format!("history {channel} {before_ts:?} {limit}"));
            Box::pin(async { Ok(vec![]) })
        }
        fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async move {
                match user_id {
                    "U1" => Ok("Alice".into()),
                    "U2" => Ok("Bob".into()),
                    _ => unsupported(),
                }
            })
        }
        fn channel_name<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async { Ok("#general".into()) })
        }
        fn permalink<'a>(
            &'a self,
            channel: &'a str,
            ts: &'a str,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async move { Ok(format!("https://s.example/{channel}/{ts}")) })
        }
        fn socket_url(&self) -> LocalFuture<'_, Result<url::Url, ApiError>> {
            Box::pin(async { unsupported() })
        }
    }

    /// GitLab fake: project 42 is "team/app", project 7 is "other/lib".
    #[derive(Default)]
    struct FakeGitlab {
        calls: RefCell<Vec<String>>,
    }

    impl FakeGitlab {
        fn log(&self, call: String) {
            self.calls.borrow_mut().push(call);
        }
    }

    impl GitlabApi for FakeGitlab {
        fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn mark_todo_done(&self, _: u64) -> LocalFuture<'_, Result<(), ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn my_open_mrs(
            &self,
            _: Option<Timestamp>,
        ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn mr<'a>(
            &'a self,
            project: &'a str,
            iid: u64,
        ) -> LocalFuture<'a, Result<MrRef, ApiError>> {
            self.log(format!("mr {project} {iid}"));
            Box::pin(async move { Ok(mr("team/app", iid)) })
        }
        fn mr_changes<'a>(
            &'a self,
            project: &'a str,
            iid: u64,
        ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>> {
            self.log(format!("changes {project} {iid}"));
            Box::pin(async {
                Ok(vec![
                    ChangedFile {
                        old_path: "a.rs".into(),
                        new_path: "a.rs".into(),
                        new_file: false,
                        deleted: false,
                        renamed: false,
                        diff: Some("@@ -1 +1 @@\n-old\n+new".into()),
                    },
                    ChangedFile {
                        old_path: "old.rs".into(),
                        new_path: "big.rs".into(),
                        new_file: false,
                        deleted: false,
                        renamed: true,
                        diff: None,
                    },
                ])
            })
        }
        fn mr_discussions<'a>(
            &'a self,
            project: &'a str,
            iid: u64,
        ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>> {
            self.log(format!("discussions {project} {iid}"));
            let note = |id: u64, system: bool, body: &str| Note {
                id,
                author: Actor {
                    id: "bob".into(),
                    name: "Bob".into(),
                    is_bot: false,
                },
                body: body.into(),
                file: Some("a.rs".into()),
                line: Some(3),
                system,
                created_at: at(),
            };
            let discussions = vec![
                Discussion {
                    id: "d1".into(),
                    resolvable: true,
                    resolved: false,
                    notes: vec![
                        note(1, false, "please rename"),
                        note(2, true, "changed the line"),
                    ],
                },
                Discussion {
                    id: "d2".into(),
                    resolvable: false,
                    resolved: false,
                    notes: vec![note(3, true, "added 1 commit")],
                },
            ];
            Box::pin(async move { Ok(discussions) })
        }
        fn head_pipeline<'a>(
            &'a self,
            _: &'a str,
            _: u64,
        ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>> {
            Box::pin(async {
                Ok(Some(Pipeline {
                    id: 9,
                    status: "failed".into(),
                    sha: "abc123".into(),
                    web_url: "https://g.example/p/9".into(),
                }))
            })
        }
        fn failed_jobs<'a>(
            &'a self,
            _: &'a str,
            _: u64,
        ) -> LocalFuture<'a, Result<Vec<crate::model::FailedJob>, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn job_log_tail<'a>(
            &'a self,
            project: &'a str,
            job_id: u64,
            max_bytes: usize,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            self.log(format!("log {project} {job_id} {max_bytes}"));
            Box::pin(async { Ok("error: test failed".into()) })
        }
        fn search_mrs<'a>(
            &'a self,
            query: &'a str,
            project: Option<&'a str>,
        ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>> {
            self.log(format!("search {query} {project:?}"));
            Box::pin(async { Ok(vec![mr("team/app", 1), mr("other/lib", 2)]) })
        }
        fn file<'a>(
            &'a self,
            project: &'a str,
            path: &'a str,
            _: Option<&'a str>,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            self.log(format!("file {project} {path}"));
            Box::pin(async move {
                match path {
                    "big.txt" => Ok("é".repeat(MAX_RESULT_BYTES)),
                    "missing.txt" => Err(ApiError::NotFound("404 File Not Found".into())),
                    _ => Ok("fn main() {}".into()),
                }
            })
        }
        fn project<'a>(
            &'a self,
            project: &'a str,
        ) -> LocalFuture<'a, Result<ProjectInfo, ApiError>> {
            self.log(format!("project {project}"));
            Box::pin(async move {
                let path = match project {
                    "42" => "team/app",
                    "7" => "other/lib",
                    _ => return unsupported(),
                };
                Ok(ProjectInfo {
                    id: 0,
                    path: path.into(),
                    ssh_url: String::new(),
                    default_branch: "main".into(),
                })
            })
        }
        fn branch_exists<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> LocalFuture<'a, Result<bool, ApiError>> {
            Box::pin(async { unsupported() })
        }
        fn create_note<'a>(
            &'a self,
            _: &'a NoteTarget,
            _: &'a str,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            self.log("create_note".into());
            Box::pin(async { unsupported() })
        }
        fn reply_to_discussion<'a>(
            &'a self,
            _: &'a NoteTarget,
            _: &'a str,
            _: &'a str,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            self.log("reply".into());
            Box::pin(async { unsupported() })
        }
        fn approve_mr<'a>(
            &'a self,
            _: &'a str,
            _: u64,
            _: &'a str,
        ) -> LocalFuture<'a, Result<(), ApiError>> {
            self.log("approve".into());
            Box::pin(async { unsupported() })
        }
        fn create_mr<'a>(
            &'a self,
            _: &'a str,
            _: &'a NewMergeRequest,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            self.log("create_mr".into());
            Box::pin(async { unsupported() })
        }
    }

    struct Setup {
        table: DaemonReadTable,
        slack: Rc<FakeSlack>,
        gitlab: Rc<FakeGitlab>,
    }

    fn setup_with(slack: FakeSlack, prefixes: &[&str]) -> Setup {
        let slack = Rc::new(slack);
        let gitlab = Rc::new(FakeGitlab::default());
        let table = DaemonReadTable::new(
            slack.clone(),
            Some(gitlab.clone()),
            Rc::new(ManualClock::new(at())),
            prefixes.iter().map(|p| (*p).to_owned()).collect(),
        );
        Setup {
            table,
            slack,
            gitlab,
        }
    }

    fn setup(prefixes: &[&str]) -> Setup {
        setup_with(FakeSlack::default(), prefixes)
    }

    fn search(query: &str) -> ReadRequest {
        ReadRequest::SlackSearch {
            query: query.into(),
            count: Some(5),
        }
    }

    #[tokio::test]
    async fn calls_land_in_the_ledger_and_close_returns_it() {
        let s = setup(&[]);
        let run = Uuid::new_v4();
        let token = s.table.open_run(run);
        assert_eq!(token.len(), 64);

        let first = s.table.call(&token, search("deploy")).await.unwrap();
        assert_eq!(first.call_id, 1);
        assert!(first.text.contains("5 matches"));
        assert!(first.text.contains("Alice"));
        assert!(first.text.contains("#general"));
        assert_eq!(first.urls.len(), 5);
        let failed = s.table.call(&token, search("boom")).await.unwrap_err();
        assert!(failed.to_string().contains("ratelimited"));

        let ledger = s.table.close_run(run);
        assert_eq!(ledger.len(), 2);
        assert_eq!(ledger[0].call_id, 1);
        assert_eq!(ledger[0].run_id, run);
        assert!(ledger[0].ok);
        assert_eq!(ledger[0].urls.len(), 5);
        assert_eq!(ledger[0].at, at());
        assert_eq!(ledger[1].call_id, 2);
        assert!(!ledger[1].ok);
        assert!(ledger[1].error.as_deref().unwrap().contains("ratelimited"));

        // The token is dead after close, and closing again returns nothing.
        let err = s.table.call(&token, search("x")).await.unwrap_err();
        assert!(matches!(err, ReadError::UnknownRun));
        assert!(s.table.close_run(run).is_empty());
    }

    #[tokio::test]
    async fn unknown_tokens_are_refused_without_an_api_call() {
        let s = setup(&[]);
        let err = s.table.call("nope", search("x")).await.unwrap_err();
        assert!(matches!(err, ReadError::UnknownRun));
        assert!(s.slack.calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn runs_get_distinct_tokens_and_reopening_replaces_the_old_one() {
        let s = setup(&[]);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let token_a = s.table.open_run(a);
        let token_b = s.table.open_run(b);
        assert_ne!(token_a, token_b);
        let again = s.table.open_run(a);
        assert!(matches!(
            s.table.call(&token_a, search("x")).await,
            Err(ReadError::UnknownRun)
        ));
        s.table.call(&again, search("x")).await.unwrap();
        assert_eq!(s.table.close_run(a).len(), 1);
        assert!(s.table.close_run(b).is_empty());
    }

    #[tokio::test]
    async fn a_run_has_a_call_limit() {
        let s = setup(&[]);
        let run = Uuid::new_v4();
        let token = s.table.open_run(run);
        for _ in 0..MAX_CALLS_PER_RUN {
            s.table.call(&token, search("x")).await.unwrap();
        }
        let err = s.table.call(&token, search("x")).await.unwrap_err();
        assert!(matches!(err, ReadError::TooManyCalls));
        assert_eq!(s.table.close_run(run).len(), MAX_CALLS_PER_RUN);
    }

    #[tokio::test]
    async fn a_run_closed_mid_call_gets_no_evidence() {
        let gate = Rc::new(Notify::new());
        let s = setup_with(
            FakeSlack {
                gate: Some(gate.clone()),
                ..FakeSlack::default()
            },
            &[],
        );
        let run = Uuid::new_v4();
        let token = s.table.open_run(run);
        let closing = async {
            tokio::task::yield_now().await;
            let ledger = s.table.close_run(run);
            gate.notify_one();
            ledger
        };
        let (result, ledger) = tokio::join!(s.table.call(&token, search("x")), closing);
        assert!(matches!(result, Err(ReadError::UnknownRun)));
        assert!(ledger.is_empty());
    }

    #[tokio::test]
    async fn threads_resolve_names_and_mentions() {
        let s = setup(&[]);
        let token = s.table.open_run(Uuid::new_v4());
        let thread = s
            .table
            .call(
                &token,
                ReadRequest::SlackThread {
                    channel: "C1".into(),
                    thread_ts: "1.0".into(),
                },
            )
            .await
            .unwrap();
        assert!(thread.text.contains("--- Alice at ts 1.0"));
        assert!(thread.text.contains("is @Bob around? @U9"));
        assert!(thread.text.contains("thanks @Alice"));
        assert!(thread.text.contains("reply in thread 1.0"));
        assert_eq!(thread.urls, ["https://s.example/C1/1.0"]);
        assert!(
            s.slack
                .calls
                .borrow()
                .contains(&format!("thread C1 1.0 {THREAD_LIMIT}"))
        );
    }

    #[tokio::test]
    async fn counts_are_capped_by_the_table() {
        let s = setup(&[]);
        let token = s.table.open_run(Uuid::new_v4());
        let many = ReadRequest::SlackSearch {
            query: "x".into(),
            count: Some(1000),
        };
        let found = s.table.call(&token, many).await.unwrap();
        // The fake returns 30, under the cap of 50.
        assert_eq!(found.urls.len(), 30);
        let history = ReadRequest::SlackChannelHistory {
            channel: "C1".into(),
            before_ts: Some("5.0".into()),
            limit: Some(1000),
        };
        let empty = s.table.call(&token, history).await.unwrap();
        assert!(empty.text.contains("No messages."));
        assert!(
            s.slack
                .calls
                .borrow()
                .contains(&format!("history C1 Some(\"5.0\") {HISTORY_MAX}"))
        );
    }

    #[tokio::test]
    async fn projects_outside_the_prefixes_are_refused_before_any_read() {
        let s = setup(&["team/"]);
        let token = s.table.open_run(Uuid::new_v4());
        let outside = ReadRequest::GitlabFile {
            project: "other/lib".into(),
            path: "a.rs".into(),
            git_ref: None,
        };
        let err = s.table.call(&token, outside).await.unwrap_err();
        assert!(matches!(&err, ReadError::Refused(why) if why.contains("other/lib")));
        // A prefix must match whole path segments.
        let sneaky = ReadRequest::GitlabJobLog {
            project: "teamwork/app".into(),
            job_id: 1,
        };
        assert!(s.table.call(&token, sneaky).await.is_err());
        // A numeric id is looked up and checked by its path.
        let by_id = ReadRequest::GitlabJobLog {
            project: "7".into(),
            job_id: 1,
        };
        assert!(s.table.call(&token, by_id).await.is_err());
        assert_eq!(s.gitlab.calls.borrow().as_slice(), ["project 7"]);

        let inside = ReadRequest::GitlabJobLog {
            project: "42".into(),
            job_id: 5,
        };
        let log = s.table.call(&token, inside).await.unwrap();
        assert!(log.text.contains("error: test failed"));
        let inside = ReadRequest::GitlabFile {
            project: "Team/App".into(),
            path: "a.rs".into(),
            git_ref: None,
        };
        assert!(s.table.call(&token, inside).await.is_ok());
    }

    #[tokio::test]
    async fn mr_search_hides_projects_outside_the_prefixes() {
        let s = setup(&["team"]);
        let token = s.table.open_run(Uuid::new_v4());
        let found = s
            .table
            .call(
                &token,
                ReadRequest::GitlabSearchMrs {
                    query: "flaky".into(),
                    project: None,
                },
            )
            .await
            .unwrap();
        assert!(found.text.contains("team/app!1"));
        assert!(!found.text.contains("other/lib!2"));
        assert!(found.text.contains("1 more are outside"));
        assert_eq!(found.urls.len(), 1);
    }

    #[tokio::test]
    async fn an_mr_shows_branches_pipeline_files_and_diffs() {
        let s = setup(&[]);
        let token = s.table.open_run(Uuid::new_v4());
        let read = s
            .table
            .call(
                &token,
                ReadRequest::GitlabMr {
                    project: "team/app".into(),
                    iid: 3,
                },
            )
            .await
            .unwrap();
        for part in [
            "team/app!3 MR 3",
            "Branches: feature -> main",
            "Head commit: abc123",
            "Head pipeline: 9 failed",
            "- big.rs (renamed from old.rs)",
            "+new",
            "big.rs: diff too large to show",
        ] {
            assert!(read.text.contains(part), "{part}\n{}", read.text);
        }
        assert_eq!(read.urls.len(), 2);
    }

    #[tokio::test]
    async fn discussions_skip_system_notes() {
        let s = setup(&[]);
        let token = s.table.open_run(Uuid::new_v4());
        let read = s
            .table
            .call(
                &token,
                ReadRequest::GitlabMrDiscussions {
                    project: "team/app".into(),
                    iid: 3,
                },
            )
            .await
            .unwrap();
        assert!(read.text.contains("discussion d1 (unresolved)"));
        assert!(read.text.contains("Bob (bob) on a.rs:3"));
        assert!(read.text.contains("please rename"));
        assert!(!read.text.contains("changed the line"));
        assert!(!read.text.contains("d2"));
    }

    #[tokio::test]
    async fn big_results_are_cut_and_failures_recorded() {
        let s = setup(&[]);
        let run = Uuid::new_v4();
        let token = s.table.open_run(run);
        let big = s
            .table
            .call(
                &token,
                ReadRequest::GitlabFile {
                    project: "team/app".into(),
                    path: "big.txt".into(),
                    git_ref: Some("v1".into()),
                },
            )
            .await
            .unwrap();
        assert!(big.truncated);
        assert!(big.text.len() <= MAX_RESULT_BYTES);
        assert!(big.text.starts_with("team/app: big.txt at v1"));
        let missing = ReadRequest::GitlabFile {
            project: "team/app".into(),
            path: "missing.txt".into(),
            git_ref: None,
        };
        let err = s.table.call(&token, missing).await.unwrap_err();
        assert!(matches!(err, ReadError::Api(ApiError::NotFound(_))));
        let ledger = s.table.close_run(run);
        assert_eq!(ledger[0].bytes, big.text.len());
        assert!(!ledger[1].ok);
    }

    #[tokio::test]
    async fn gitlab_reads_are_refused_when_gitlab_is_off() {
        let table = DaemonReadTable::new(
            Rc::new(FakeSlack::default()),
            None,
            Rc::new(ManualClock::new(at())),
            vec![],
        );
        let token = table.open_run(Uuid::new_v4());
        let err = table
            .call(
                &token,
                ReadRequest::GitlabMr {
                    project: "g/r".into(),
                    iid: 1,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ReadError::Refused(why) if why.contains("not configured")));
    }

    #[tokio::test]
    async fn the_table_never_writes() {
        let s = setup(&[]);
        let token = s.table.open_run(Uuid::new_v4());
        for request in [
            search("x"),
            ReadRequest::GitlabMr {
                project: "team/app".into(),
                iid: 1,
            },
            ReadRequest::GitlabSearchMrs {
                query: "q".into(),
                project: Some("team/app".into()),
            },
        ] {
            let _ = s.table.call(&token, request).await;
        }
        let writes = [
            "post_message",
            "create_note",
            "reply",
            "approve",
            "create_mr",
        ];
        for call in s
            .slack
            .calls
            .borrow()
            .iter()
            .chain(s.gitlab.calls.borrow().iter())
        {
            assert!(!writes.contains(&call.as_str()), "{call}");
        }
    }

    #[tokio::test]
    async fn bad_lines_get_error_replies() {
        let s = setup(&[]);
        for line in [
            "",
            "{",
            r#"{"token":"t"}"#,
            r#"{"token":"t","request":{"tool":"slack_post","args":{}}}"#,
        ] {
            let reply: BridgeReply =
                serde_json::from_str(&handle_line(&s.table, line).await).unwrap();
            assert!(matches!(reply, BridgeReply::Error { .. }), "{line}");
        }
        let line = serde_json::to_string(&BridgeRequest {
            token: "unknown".into(),
            request: search("x"),
        })
        .unwrap();
        let reply: BridgeReply = serde_json::from_str(&handle_line(&s.table, &line).await).unwrap();
        assert_eq!(
            reply,
            BridgeReply::Error {
                message: "unknown or finished run".into()
            }
        );
    }

    #[tokio::test]
    async fn bind_replaces_a_stale_socket_and_keeps_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.sock");
        drop(bind(&path).unwrap());
        // The file is left behind, like after a crash; binding again replaces it.
        assert!(path.exists());
        let listener = bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(listener);

        let file = dir.path().join("not-a-socket");
        std::fs::write(&file, "keep me").unwrap();
        let err = bind(&file).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");
    }

    #[tokio::test]
    async fn the_socket_serves_bridge_calls_until_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.sock");
        let s = setup(&[]);
        let run = Uuid::new_v4();
        let token = s.table.open_run(run);
        let table: Rc<dyn ReadTable> = Rc::new(s.table);
        let (stop, stopped) = watch::channel(false);
        let server = serve(bind(&path).unwrap(), Rc::clone(&table), stopped);

        let client = async {
            let forward = SocketForward {
                settings: ClientSettings {
                    socket: path.clone(),
                    token: token.clone(),
                },
            };
            let request = BridgeRequest {
                token: token.clone(),
                request: search("deploy"),
            };
            let first = forward.forward(&request).await.unwrap();
            let second = forward.forward(&request).await.unwrap();

            // One connection may carry several calls, and a too long line is refused.
            let stream = UnixStream::connect(&path).await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = serde_json::to_vec(&request).unwrap();
            line.push(b'\n');
            write.write_all(&line).await.unwrap();
            write.write_all(&line).await.unwrap();
            let mut long = vec![b'x'; MAX_LINE_BYTES + 10];
            long.push(b'\n');
            write.write_all(&long).await.unwrap();
            let mut replies = Vec::new();
            while let Ok(CappedLine::Line(reply)) =
                super::super::read_capped_line(&mut reader, 1 << 20).await
            {
                replies.push(serde_json::from_str::<BridgeReply>(&reply).unwrap());
            }
            stop.send(true).unwrap();
            (first, second, replies)
        };

        let (served, (first, second, replies)) = tokio::join!(server, client);
        served.unwrap();
        assert!(matches!(first, BridgeReply::Ok { response } if response.call_id == 1));
        assert!(matches!(second, BridgeReply::Ok { response } if response.call_id == 2));
        assert_eq!(replies.len(), 3);
        assert!(
            matches!(&replies[2], BridgeReply::Error { message } if message.contains("longer"))
        );
        assert_eq!(table.close_run(run).len(), 4);
    }
}
