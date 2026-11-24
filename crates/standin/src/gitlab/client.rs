//! The GitLab REST client over reqwest.
//!
//! Owner: the GitLab engineer.
//! Implements `traits::GitlabApi` with `GitlabClient`.
//!
//! Rules, ported from v1 `src/gitlab.ts`:
//! - Base URL `https://<gitlab.host>/api/v4`, token in the `PRIVATE-TOKEN` header.
//! - Paging with `per_page=100` and the `x-next-page` header, at most `MAX_PAGES` pages.
//! - Error bodies are cut to 200 characters with the token redacted, because they reach logs and
//!   the owner.
//! - 401 and 403 become `ApiError::Auth`, 404 `ApiError::NotFound`, 429 `ApiError::RateLimited`
//!   with `Retry-After`.
//! - A job log that answers 404 or 403 becomes "(no log available)" instead of an error.
//! - Job log tails keep the last `LOG_TAIL_LINES` lines and at most `LOG_TAIL_CHARS` characters.
//! - `approve_mr` sends `sha`, so GitLab refuses the approval when the head moved.
//! - `create_mr` sets `remove_source_branch: true`.
//! - Every request has a 30 second timeout.
//! - Project paths are URL-encoded ("group/repo" becomes "group%2Frepo").
//!
//! More rules that v2 adds:
//! - GitLab responses are untrusted input. A field with the wrong type becomes `ApiError::Decode`,
//!   never a panic and never a silent default that could reach a dedupe key or a git command.
//! - In a list, one MR that cannot be read is skipped with a warning, so it does not hide the
//!   others. A transient error (network, rate limit, 5xx) fails the whole call instead, because
//!   a silently shorter list would let the intake cursor move past MRs it never saw.
//! - Note bodies and MR descriptions pass through `neutralize_quick_actions` here as well as in
//!   the executor. The function is idempotent, so the second pass changes nothing, and no path
//!   through this client can post a quick action.
//! - Job logs and files are read with a size limit while they stream in, so a huge trace never
//!   sits in memory.
//! - `search_mrs` without a project searches only inside the top-level groups the token's user
//!   belongs to. On gitlab.com a global search would return strangers' public MRs.
//!
//! The HTTP layer is the `Transport` trait in `http.rs`, so tests use a fake; no test talks to
//! GitLab.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::http::{
    BodyLimit, HttpRequest, HttpResponse, Method, ReqwestTransport, Transport, check_status,
};
use super::{neutralize_quick_actions, strip_controls};
use crate::model::{
    Actor, ChangedFile, Discussion, FailedJob, GitlabTodo, MrRef, Note, NoteTarget, Noteable,
    Pipeline, ProjectInfo, Timestamp, TodoAction, TodoTargetType,
};
use crate::secrets::Secret;
use crate::traits::{ApiError, GitlabApi, GitlabUser, LocalFuture, NewMergeRequest};

pub const PER_PAGE: u32 = 100;
pub const MAX_PAGES: u32 = 20;
pub const LOG_TAIL_LINES: usize = 80;
pub const LOG_TAIL_CHARS: usize = 8000;

/// At most this many failed jobs are read per pipeline. The rest add little and cost downloads.
pub const MAX_FAILED_JOBS: usize = 5;
/// How many MRs one search returns.
pub const SEARCH_LIMIT: usize = 20;
/// Files larger than this are cut, with a note at the end.
pub const FILE_MAX_BYTES: usize = 512 * 1024;
/// The least that is downloaded from the end of a job trace before it is cleaned and cut.
pub const TRACE_DOWNLOAD_MIN_BYTES: usize = 64 * 1024;
/// What a job log becomes when GitLab has none or the token may not read it.
pub const NO_LOG: &str = "(no log available)";
/// What a binary file becomes.
pub const BINARY_FILE: &str = "(binary file, not shown)";

/// The GitLab REST client.
pub struct GitlabClient {
    transport: Box<dyn Transport>,
    /// `https://<host>/api/v4/`.
    base: url::Url,
    /// `https://<host>/`, for web links to notes.
    web: url::Url,
    /// Kept only to redact it from error bodies; the transport sends it.
    token: Secret,
    me: RefCell<Option<GitlabUser>>,
    /// Project lookups by numeric id and by path.
    projects: RefCell<HashMap<String, ProjectInfo>>,
    /// Ids of the top-level groups the token's user belongs to.
    top_groups: RefCell<Option<Vec<u64>>>,
}

impl GitlabClient {
    /// A client for `https://<host>/api/v4/`.
    pub fn new(host: &str, token: Secret) -> Result<GitlabClient, ApiError> {
        let host = host.trim();
        if host.is_empty() || host.contains("://") || host.contains(['/', '?', '#', '@']) {
            return Err(ApiError::Decode(format!(
                "gitlab.host must be a bare host name such as gitlab.com, not {host:?}"
            )));
        }
        let base = url::Url::parse(&format!("https://{host}/api/v4/"))
            .map_err(|err| ApiError::Decode(format!("gitlab.host {host:?}: {err}")))?;
        GitlabClient::with_base(base, token)
    }

    /// A client for another base URL, for tests against a local fake.
    pub fn with_base(base: url::Url, token: Secret) -> Result<GitlabClient, ApiError> {
        let transport = ReqwestTransport::new(token.clone())?;
        Ok(GitlabClient::with_transport(
            base,
            token,
            Box::new(transport),
        ))
    }

    /// A client over any transport. Tests pass a fake here.
    pub fn with_transport(
        mut base: url::Url,
        token: Secret,
        transport: Box<dyn Transport>,
    ) -> GitlabClient {
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let mut web = base.clone();
        let web_path = base
            .path()
            .strip_suffix("api/v4/")
            .unwrap_or(base.path())
            .to_owned();
        web.set_path(&web_path);
        web.set_query(None);
        GitlabClient {
            transport,
            base,
            web,
            token,
            me: RefCell::new(None),
            projects: RefCell::new(HashMap::new()),
            top_groups: RefCell::new(None),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Requests
    // -----------------------------------------------------------------------------------------

    /// Builds the URL for an API path whose segments are already encoded.
    fn url(&self, path: &str, query: &[(&str, String)]) -> Result<url::Url, ApiError> {
        let mut url = self
            .base
            .join(path)
            .map_err(|err| ApiError::Decode(format!("bad request path {path:?}: {err}")))?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        Ok(url)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        json: Option<Value>,
        limit: BodyLimit,
    ) -> Result<HttpResponse, ApiError> {
        let url = self.url(path, query)?;
        let response = self
            .transport
            .send(HttpRequest {
                method,
                url,
                json,
                limit,
            })
            .await?;
        check_status(
            &response,
            &format!("{} /{path}", method.as_str()),
            &self.token,
        )?;
        Ok(response)
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value, ApiError> {
        let response = self
            .send(Method::Get, path, query, None, BodyLimit::All)
            .await?;
        decode_json(&response.body, path)
    }

    async fn post_json(&self, path: &str, body: Value) -> Result<Value, ApiError> {
        let response = self
            .send(Method::Post, path, &[], Some(body), BodyLimit::All)
            .await?;
        if response.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        decode_json(&response.body, path)
    }

    /// Every page of a list, following `x-next-page`, at most `MAX_PAGES` pages.
    async fn get_all(&self, path: &str, query: &[(&str, String)]) -> Result<Vec<Value>, ApiError> {
        let mut items = Vec::new();
        let mut page = "1".to_owned();
        for _ in 0..MAX_PAGES {
            let mut paged = query.to_vec();
            paged.push(("per_page", PER_PAGE.to_string()));
            paged.push(("page", page.clone()));
            let response = self
                .send(Method::Get, path, &paged, None, BodyLimit::All)
                .await?;
            match decode_json(&response.body, path)? {
                Value::Array(list) => items.extend(list),
                _ => return Err(ApiError::Decode(format!("{path}: expected a list"))),
            }
            let next = response.next_page.trim();
            // A next page that is not a plain number is a misbehaving server; stop there.
            if next.is_empty() || !next.bytes().all(|b| b.is_ascii_digit()) || next == page {
                break;
            }
            page = next.to_owned();
        }
        Ok(items)
    }

    // -----------------------------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------------------------

    fn mr_path(project: &str, iid: u64) -> Result<String, ApiError> {
        Ok(format!(
            "projects/{}/merge_requests/{iid}",
            path_segment(project)?
        ))
    }

    fn noteable_path(target: &NoteTarget) -> Result<String, ApiError> {
        let kind = match target.noteable {
            Noteable::MergeRequest => "merge_requests",
            Noteable::Issue => "issues",
        };
        Ok(format!(
            "projects/{}/{kind}/{}",
            path_segment(&target.project)?,
            target.iid
        ))
    }

    /// A project, cached by id and by path.
    async fn project_info(&self, project: &str) -> Result<ProjectInfo, ApiError> {
        if let Some(found) = self.projects.borrow().get(project) {
            return Ok(found.clone());
        }
        let path = format!("projects/{}", path_segment(project)?);
        let info = parse_project(&self.get_json(&path, &[]).await?)?;
        let mut cache = self.projects.borrow_mut();
        cache.insert(info.id.to_string(), info.clone());
        cache.insert(info.path.clone(), info.clone());
        Ok(info)
    }

    /// Decodes an MR and adds the SSH URL of its target project.
    async fn mr_ref(&self, raw: &Value) -> Result<MrRef, ApiError> {
        let project_id = u64_field(raw, "project_id", "merge_request")?;
        let project = self.project_info(&project_id.to_string()).await?;
        parse_mr(raw, &project.ssh_url)
    }

    /// Decodes a list of MRs. MRs without commits have no sha and nothing to review yet, so they
    /// are left out. An MR that cannot be decoded is skipped with a warning; transient errors
    /// fail the call (see the module docs).
    async fn mr_refs(&self, raw: Vec<Value>, what: &str) -> Result<Vec<MrRef>, ApiError> {
        let mut refs = Vec::with_capacity(raw.len());
        for item in &raw {
            if !item.get("sha").is_some_and(Value::is_string) {
                continue;
            }
            match self.mr_ref(item).await {
                Ok(mr) => refs.push(mr),
                Err(err) if err.is_transient() => return Err(err),
                Err(err) => {
                    tracing::warn!(error = %err, "gitlab: skipping a merge request in {what}")
                }
            }
        }
        Ok(refs)
    }

    async fn top_level_groups(&self) -> Result<Vec<u64>, ApiError> {
        if let Some(groups) = self.top_groups.borrow().as_ref() {
            return Ok(groups.clone());
        }
        let raw = self
            .get_all(
                "groups",
                &[
                    ("top_level_only", "true".to_owned()),
                    ("min_access_level", "10".to_owned()),
                ],
            )
            .await?;
        let groups = raw
            .iter()
            .map(|group| u64_field(group, "id", "group"))
            .collect::<Result<Vec<_>, _>>()?;
        *self.top_groups.borrow_mut() = Some(groups.clone());
        Ok(groups)
    }

    /// The web link to a note, built from the project path, because the notes API does not
    /// return one.
    async fn note_url(&self, target: &NoteTarget, note: &Value) -> Result<String, ApiError> {
        let id = u64_field(note, "id", "note")?;
        let path = if target.project.bytes().all(|b| b.is_ascii_digit()) {
            self.project_info(&target.project).await?.path
        } else {
            target.project.clone()
        };
        let kind = match target.noteable {
            Noteable::MergeRequest => "merge_requests",
            Noteable::Issue => "issues",
        };
        Ok(format!(
            "{}{}/-/{kind}/{}#note_{id}",
            self.web,
            path.trim_matches('/'),
            target.iid
        ))
    }
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

/// URL-encodes a project path or id for use in a request path.
pub fn encode_project(project: &str) -> String {
    encode_component(project)
}

/// Percent-encodes everything except the unreserved characters, so "/" becomes "%2F".
fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// One encoded path segment. Empty, "." and ".." are refused, because a URL parser would treat
/// them as directory steps and send the request somewhere else.
fn path_segment(text: &str) -> Result<String, ApiError> {
    if text.is_empty() || text == "." || text == ".." {
        return Err(ApiError::NotFound(format!("invalid path {text:?}")));
    }
    Ok(encode_component(text))
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

fn decode_json(body: &[u8], path: &str) -> Result<Value, ApiError> {
    serde_json::from_slice(body)
        .map_err(|err| ApiError::Decode(format!("{path}: the body is not JSON ({err})")))
}

fn object<'a>(raw: &'a Value, what: &str) -> Result<&'a serde_json::Map<String, Value>, ApiError> {
    raw.as_object()
        .ok_or_else(|| ApiError::Decode(format!("expected {what} to be an object")))
}

fn field<'a>(raw: &'a Value, key: &str, what: &str) -> Result<&'a Value, ApiError> {
    object(raw, what)?
        .get(key)
        .ok_or_else(|| ApiError::Decode(format!("{what}.{key} is missing")))
}

fn str_field<'a>(raw: &'a Value, key: &str, what: &str) -> Result<&'a str, ApiError> {
    field(raw, key, what)?
        .as_str()
        .ok_or_else(|| ApiError::Decode(format!("expected {what}.{key} to be a string")))
}

fn u64_field(raw: &Value, key: &str, what: &str) -> Result<u64, ApiError> {
    field(raw, key, what)?
        .as_u64()
        .ok_or_else(|| ApiError::Decode(format!("expected {what}.{key} to be an integer")))
}

fn bool_or_false(raw: &Value, key: &str) -> bool {
    raw.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn opt_str<'a>(raw: &'a Value, key: &str) -> Option<&'a str> {
    raw.get(key).and_then(Value::as_str)
}

fn time_field(raw: &Value, key: &str, what: &str) -> Result<Timestamp, ApiError> {
    let text = str_field(raw, key, what)?;
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|time| time.with_timezone(&chrono::Utc))
        .map_err(|err| ApiError::Decode(format!("{what}.{key} {text:?} is not a time: {err}")))
}

/// A GitLab user object as an `Actor`. The id is the username, which is what `trust.people`
/// lists.
fn actor(raw: &Value, what: &str) -> Result<Actor, ApiError> {
    let username = str_field(raw, "username", what)?.to_owned();
    let is_bot = bool_or_false(raw, "bot") || looks_like_bot(&username);
    Ok(Actor {
        name: opt_str(raw, "name").unwrap_or_default().to_owned(),
        id: username,
        is_bot,
    })
}

/// GitLab's own bot accounts: project and group access tokens ("project_12_bot_ab12"), and
/// accounts named "...-bot" or "..._bot" (for example "support-bot", "alert-bot").
fn looks_like_bot(username: &str) -> bool {
    let token_bot = ["project_", "group_"].iter().any(|prefix| {
        username.strip_prefix(prefix).is_some_and(|rest| {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            digits > 0 && rest[digits..].starts_with("_bot")
        })
    });
    token_bot || username.ends_with("-bot") || username.ends_with("_bot") || username == "ghost"
}

fn parse_project(raw: &Value) -> Result<ProjectInfo, ApiError> {
    Ok(ProjectInfo {
        id: u64_field(raw, "id", "project")?,
        path: str_field(raw, "path_with_namespace", "project")?.to_owned(),
        ssh_url: str_field(raw, "ssh_url_to_repo", "project")?.to_owned(),
        // GitLab sends null for a repository without commits. That fails here, and there is
        // nothing to branch from anyway.
        default_branch: str_field(raw, "default_branch", "project")?.to_owned(),
    })
}

/// Decodes one merge request object.
pub fn parse_mr(raw: &serde_json::Value, ssh_url: &str) -> Result<MrRef, ApiError> {
    const WHAT: &str = "merge_request";
    let project_id = u64_field(raw, "project_id", WHAT)?;
    let full = str_field(
        field(raw, "references", WHAT)?,
        "full",
        "merge_request.references",
    )?;
    let project_path = match full.rsplit_once('!') {
        Some((path, iid)) if !path.is_empty() && iid.bytes().all(|b| b.is_ascii_digit()) => path,
        _ => {
            return Err(ApiError::Decode(format!(
                "merge_request.references.full {full:?} is not <project>!<iid>"
            )));
        }
    };
    // source_project_id is null when the fork was deleted. That still counts as a fork: there
    // is no branch standin could push to.
    let from_fork = raw.get("source_project_id").and_then(Value::as_u64) != Some(project_id);
    Ok(MrRef {
        project_id,
        project_path: project_path.to_owned(),
        iid: u64_field(raw, "iid", WHAT)?,
        title: str_field(raw, "title", WHAT)?.to_owned(),
        web_url: str_field(raw, "web_url", WHAT)?.to_owned(),
        source_branch: str_field(raw, "source_branch", WHAT)?.to_owned(),
        target_branch: str_field(raw, "target_branch", WHAT)?.to_owned(),
        head_sha: str_field(raw, "sha", WHAT)?.to_owned(),
        author: str_field(
            field(raw, "author", WHAT)?,
            "username",
            "merge_request.author",
        )?
        .to_owned(),
        // Always the target project. It serves the head of every MR, fork or not, and the owner
        // can read it, which is not true for a private fork.
        ssh_url: ssh_url.to_owned(),
        from_fork,
        open: opt_str(raw, "state") == Some("opened"),
        draft: bool_or_false(raw, "draft") || bool_or_false(raw, "work_in_progress"),
        updated_at: time_field(raw, "updated_at", WHAT)?,
    })
}

fn todo_action(name: &str) -> TodoAction {
    match name {
        "mentioned" => TodoAction::Mentioned,
        "directly_addressed" => TodoAction::DirectlyAddressed,
        "review_requested" => TodoAction::ReviewRequested,
        "assigned" => TodoAction::Assigned,
        "build_failed" => TodoAction::BuildFailed,
        "approval_required" => TodoAction::ApprovalRequired,
        "unmergeable" => TodoAction::Unmergeable,
        "marked" => TodoAction::Marked,
        _ => TodoAction::Other,
    }
}

/// Decodes one todo object. Todos whose target type standin does not handle get
/// `TodoTargetType::Other`.
pub fn parse_todo(raw: &serde_json::Value) -> Result<GitlabTodo, ApiError> {
    const WHAT: &str = "todo";
    let target_type = match opt_str(raw, "target_type") {
        Some("MergeRequest") => TodoTargetType::MergeRequest,
        Some("Issue") => TodoTargetType::Issue,
        _ => TodoTargetType::Other,
    };
    let id = u64_field(raw, "id", WHAT)?;
    let action = todo_action(str_field(raw, "action_name", WHAT)?);
    let author = actor(field(raw, "author", WHAT)?, "todo.author")?;
    let body = opt_str(raw, "body").unwrap_or_default().to_owned();
    let created_at = time_field(raw, "created_at", WHAT)?;

    if target_type == TodoTargetType::Other {
        // Commits, epics, designs: recorded and skipped, so only the basics must be present.
        let project = raw.get("project").filter(|p| p.is_object());
        let target = raw.get("target").filter(|t| t.is_object());
        return Ok(GitlabTodo {
            id,
            action,
            target_type,
            project_id: project
                .and_then(|p| p.get("id"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            project_path: project
                .and_then(|p| opt_str(p, "path_with_namespace"))
                .unwrap_or_default()
                .to_owned(),
            iid: target
                .and_then(|t| t.get("iid"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            target_title: target
                .and_then(|t| opt_str(t, "title"))
                .unwrap_or_default()
                .to_owned(),
            target_url: opt_str(raw, "target_url").unwrap_or_default().to_owned(),
            author,
            body,
            created_at,
        });
    }

    let project = field(raw, "project", WHAT)?;
    let target = field(raw, "target", WHAT)?;
    Ok(GitlabTodo {
        id,
        action,
        target_type,
        project_id: u64_field(project, "id", "todo.project")?,
        project_path: str_field(project, "path_with_namespace", "todo.project")?.to_owned(),
        iid: u64_field(target, "iid", "todo.target")?,
        target_title: str_field(target, "title", "todo.target")?.to_owned(),
        target_url: str_field(raw, "target_url", WHAT)?.to_owned(),
        author,
        body,
        created_at,
    })
}

fn parse_note(raw: &Value) -> Result<Note, ApiError> {
    const WHAT: &str = "note";
    let position = raw.get("position").filter(|p| p.is_object());
    Ok(Note {
        id: u64_field(raw, "id", WHAT)?,
        author: actor(field(raw, "author", WHAT)?, "note.author")?,
        body: str_field(raw, "body", WHAT)?.to_owned(),
        file: position
            .and_then(|p| opt_str(p, "new_path"))
            .map(str::to_owned),
        line: position
            .and_then(|p| p.get("new_line"))
            .and_then(Value::as_u64)
            .and_then(|line| u32::try_from(line).ok()),
        system: bool_or_false(raw, "system"),
        created_at: time_field(raw, "created_at", WHAT)?,
    })
}

/// Decodes one discussion object.
pub fn parse_discussion(raw: &serde_json::Value) -> Result<Discussion, ApiError> {
    let id = str_field(raw, "id", "discussion")?.to_owned();
    let raw_notes = field(raw, "notes", "discussion")?
        .as_array()
        .ok_or_else(|| ApiError::Decode("expected discussion.notes to be a list".into()))?;
    let resolvable_notes: Vec<&Value> = raw_notes
        .iter()
        .filter(|note| bool_or_false(note, "resolvable"))
        .collect();
    let resolvable = !resolvable_notes.is_empty();
    let resolved = resolvable
        && resolvable_notes
            .iter()
            .all(|note| bool_or_false(note, "resolved"));
    let notes = raw_notes
        .iter()
        .map(parse_note)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Discussion {
        id,
        resolvable,
        resolved,
        notes,
    })
}

fn parse_changed_file(raw: &Value) -> Result<ChangedFile, ApiError> {
    const WHAT: &str = "diff";
    let diff = opt_str(raw, "diff").unwrap_or_default();
    let left_out = bool_or_false(raw, "too_large") || bool_or_false(raw, "collapsed");
    Ok(ChangedFile {
        old_path: str_field(raw, "old_path", WHAT)?.to_owned(),
        new_path: str_field(raw, "new_path", WHAT)?.to_owned(),
        new_file: bool_or_false(raw, "new_file"),
        deleted: bool_or_false(raw, "deleted_file"),
        renamed: bool_or_false(raw, "renamed_file"),
        diff: if diff.is_empty() && left_out {
            None
        } else {
            Some(diff.to_owned())
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------------------------

/// Removes what a terminal would not show: ANSI escape sequences, and for each line everything
/// before its last carriage return, which is how GitLab's section markers and progress bars
/// overwrite a line.
pub fn clean_log(log: &str) -> String {
    let mut out = String::with_capacity(log.len());
    for (index, line) in log.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        let visible = line.rsplit('\r').next().unwrap_or(line);
        strip_ansi_into(visible, &mut out);
    }
    out
}

/// Copies `text` without ANSI escape sequences: CSI ("ESC [ ... final"), OSC ("ESC ] ... BEL"
/// or "ESC \\") and two-byte escapes.
fn strip_ansi_into(text: &str, out: &mut String) {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                // Parameters and intermediates, then one final byte in '@'..='~'.
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

/// Keeps the end of a job log, per the module rules: the log is cleaned, then the last
/// `LOG_TAIL_LINES` lines are kept, then at most the last `LOG_TAIL_CHARS` characters.
pub fn log_tail(log: &str) -> String {
    let cleaned = clean_log(log);
    let trimmed = cleaned.trim_end_matches(['\n', ' ', '\t']);
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let start = lines.len().saturating_sub(LOG_TAIL_LINES);
    let tail = lines[start..].join("\n");
    let count = tail.chars().count();
    if count > LOG_TAIL_CHARS {
        tail.chars().skip(count - LOG_TAIL_CHARS).collect()
    } else {
        tail
    }
}

/// The last `max_bytes` bytes of `text`, starting on a character boundary.
fn tail_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Turns the end of a downloaded trace into text. When the download was cut, the first partial
/// line is dropped too, so the tail starts on a whole line.
fn trace_text(body: &[u8], truncated: bool) -> String {
    // A cut can land inside a UTF-8 character; skip its continuation bytes.
    let start = if truncated {
        body.iter()
            .position(|b| (b & 0b1100_0000) != 0b1000_0000)
            .unwrap_or(body.len())
    } else {
        0
    };
    let text = String::from_utf8_lossy(&body[start..]);
    if truncated && let Some((_, rest)) = text.split_once('\n') {
        return rest.to_owned();
    }
    text.into_owned()
}

// ---------------------------------------------------------------------------------------------
// GitlabApi
// ---------------------------------------------------------------------------------------------

impl GitlabApi for GitlabClient {
    fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>> {
        Box::pin(async move {
            if let Some(me) = self.me.borrow().as_ref() {
                return Ok(me.clone());
            }
            let raw = self.get_json("user", &[]).await?;
            let me = GitlabUser {
                id: u64_field(&raw, "id", "user")?,
                username: str_field(&raw, "username", "user")?.to_owned(),
            };
            *self.me.borrow_mut() = Some(me.clone());
            Ok(me)
        })
    }

    fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>> {
        Box::pin(async move {
            let raw = self
                .get_all("todos", &[("state", "pending".to_owned())])
                .await?;
            let mut todos = Vec::with_capacity(raw.len());
            for item in &raw {
                // One todo with an odd shape must not hide the others.
                match parse_todo(item) {
                    Ok(todo) => todos.push(todo),
                    Err(err) => tracing::warn!(error = %err, "gitlab: skipping a todo"),
                }
            }
            Ok(todos)
        })
    }

    fn mark_todo_done(&self, id: u64) -> LocalFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            self.post_json(&format!("todos/{id}/mark_as_done"), json!({}))
                .await?;
            Ok(())
        })
    }

    fn my_open_mrs(
        &self,
        updated_after: Option<Timestamp>,
    ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>> {
        Box::pin(async move {
            let mut query = vec![
                ("scope", "created_by_me".to_owned()),
                ("state", "opened".to_owned()),
                ("order_by", "updated_at".to_owned()),
                ("sort", "asc".to_owned()),
            ];
            if let Some(after) = updated_after {
                query.push((
                    "updated_after",
                    after.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                ));
            }
            let raw = self.get_all("merge_requests", &query).await?;
            self.mr_refs(raw, "the owner's merge requests").await
        })
    }

    fn mr<'a>(&'a self, project: &'a str, iid: u64) -> LocalFuture<'a, Result<MrRef, ApiError>> {
        Box::pin(async move {
            let raw = self.get_json(&Self::mr_path(project, iid)?, &[]).await?;
            self.mr_ref(&raw).await
        })
    }

    fn mr_description<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let raw = self.get_json(&Self::mr_path(project, iid)?, &[]).await?;
            Ok(raw
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned())
        })
    }

    fn mr_changes<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>> {
        Box::pin(async move {
            let mr_path = Self::mr_path(project, iid)?;
            // `/diffs` pages and exists since GitLab 15.7. Older servers only have `/changes`.
            let raw = match self.get_all(&format!("{mr_path}/diffs"), &[]).await {
                Ok(raw) => raw,
                Err(ApiError::NotFound(_)) => {
                    let changes = self.get_json(&format!("{mr_path}/changes"), &[]).await?;
                    field(&changes, "changes", "merge_request")?
                        .as_array()
                        .cloned()
                        .ok_or_else(|| {
                            ApiError::Decode("expected merge_request.changes to be a list".into())
                        })?
                }
                Err(err) => return Err(err),
            };
            raw.iter().map(parse_changed_file).collect()
        })
    }

    fn mr_discussions<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>> {
        Box::pin(async move {
            let path = format!("{}/discussions", Self::mr_path(project, iid)?);
            let raw = self.get_all(&path, &[]).await?;
            raw.iter().map(parse_discussion).collect()
        })
    }

    /// The head pipeline from the MR detail. Its `sha` is the MR head it belongs to, not the
    /// pipeline's own sha: for merged results and merge train pipelines that is a temporary
    /// merge commit, so staleness must be checked against the MR head (as v1 did).
    ///
    /// A plain branch pipeline runs on the commit itself. When its own sha is not the MR head, it
    /// belongs to an earlier push whose successor has no pipeline yet, so this returns `None`.
    fn head_pipeline<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>> {
        Box::pin(async move {
            let detail = self.get_json(&Self::mr_path(project, iid)?, &[]).await?;
            let Some(pipeline) = detail.get("head_pipeline").filter(|p| p.is_object()) else {
                return Ok(None);
            };
            let head = str_field(&detail, "sha", "merge_request")?;
            let branch_pipeline = pipeline
                .get("ref")
                .and_then(Value::as_str)
                .is_some_and(|r| !r.starts_with("refs/"));
            let own_sha = pipeline.get("sha").and_then(Value::as_str);
            if branch_pipeline && own_sha.is_some_and(|sha| sha != head) {
                return Ok(None);
            }
            Ok(Some(Pipeline {
                id: u64_field(pipeline, "id", "head_pipeline")?,
                status: str_field(pipeline, "status", "head_pipeline")?.to_owned(),
                sha: head.to_owned(),
                web_url: str_field(pipeline, "web_url", "head_pipeline")?.to_owned(),
            }))
        })
    }

    fn failed_jobs<'a>(
        &'a self,
        project: &'a str,
        pipeline_id: u64,
    ) -> LocalFuture<'a, Result<Vec<FailedJob>, ApiError>> {
        Box::pin(async move {
            let path = format!(
                "projects/{}/pipelines/{pipeline_id}/jobs",
                path_segment(project)?
            );
            let raw = self
                .get_all(&path, &[("scope[]", "failed".to_owned())])
                .await?;
            let mut jobs = Vec::new();
            // A failed job with allow_failure does not fail the pipeline, so there is nothing to
            // fix in it.
            let blocking = raw
                .iter()
                .filter(|job| !bool_or_false(job, "allow_failure"));
            for job in blocking.take(MAX_FAILED_JOBS) {
                let id = u64_field(job, "id", "job")?;
                jobs.push(FailedJob {
                    id,
                    name: str_field(job, "name", "job")?.to_owned(),
                    stage: str_field(job, "stage", "job")?.to_owned(),
                    web_url: str_field(job, "web_url", "job")?.to_owned(),
                    log_tail: self.job_log_tail(project, id, LOG_TAIL_CHARS).await?,
                });
            }
            Ok(jobs)
        })
    }

    fn job_log_tail<'a>(
        &'a self,
        project: &'a str,
        job_id: u64,
        max_bytes: usize,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let path = format!("projects/{}/jobs/{job_id}/trace", path_segment(project)?);
            let download = max_bytes.saturating_mul(4).max(TRACE_DOWNLOAD_MIN_BYTES);
            let response = match self
                .send(Method::Get, &path, &[], None, BodyLimit::Tail(download))
                .await
            {
                Ok(response) => response,
                // 404: the job never wrote a log. 403: the token may not read it. Neither
                // changes on a retry, so the job is reported without a log.
                Err(ApiError::NotFound(_) | ApiError::Auth(_)) => return Ok(NO_LOG.to_owned()),
                Err(err) => return Err(err),
            };
            let text = trace_text(&response.body, response.truncated);
            let tail = log_tail(&text);
            if tail.trim().is_empty() {
                return Ok(NO_LOG.to_owned());
            }
            Ok(tail_bytes(&tail, max_bytes).to_owned())
        })
    }

    fn search_mrs<'a>(
        &'a self,
        query: &'a str,
        project: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>> {
        Box::pin(async move {
            let params = [
                ("search", query.to_owned()),
                ("scope", "all".to_owned()),
                ("state", "all".to_owned()),
                ("order_by", "updated_at".to_owned()),
                ("sort", "desc".to_owned()),
                ("per_page", SEARCH_LIMIT.to_string()),
            ];
            let paths = match project {
                Some(project) => vec![format!(
                    "projects/{}/merge_requests",
                    path_segment(project)?
                )],
                None => self
                    .top_level_groups()
                    .await?
                    .into_iter()
                    .map(|group| format!("groups/{group}/merge_requests"))
                    .collect(),
            };
            let mut raw = Vec::new();
            for path in &paths {
                match self.get_json(path, &params).await? {
                    Value::Array(list) => raw.extend(list),
                    _ => return Err(ApiError::Decode(format!("{path}: expected a list"))),
                }
            }
            let mut found = self.mr_refs(raw, "a search").await?;
            let mut seen = HashSet::new();
            found.retain(|mr| seen.insert((mr.project_id, mr.iid)));
            found.sort_by_key(|mr| std::cmp::Reverse(mr.updated_at));
            found.truncate(SEARCH_LIMIT);
            Ok(found)
        })
    }

    fn file<'a>(
        &'a self,
        project: &'a str,
        path: &'a str,
        git_ref: Option<&'a str>,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let request_path = format!(
                "projects/{}/repository/files/{}/raw",
                path_segment(project)?,
                path_segment(path.trim_start_matches('/'))?
            );
            let query: Vec<(&str, String)> = git_ref
                .map(|git_ref| vec![("ref", git_ref.to_owned())])
                .unwrap_or_default();
            let response = self
                .send(
                    Method::Get,
                    &request_path,
                    &query,
                    None,
                    BodyLimit::Head(FILE_MAX_BYTES),
                )
                .await?;
            let sniff = &response.body[..response.body.len().min(8192)];
            if sniff.contains(&0) {
                return Ok(BINARY_FILE.to_owned());
            }
            let mut text = String::from_utf8_lossy(&response.body).into_owned();
            if response.truncated {
                text.push_str(&format!(
                    "\n(cut: the file is longer than {FILE_MAX_BYTES} bytes)"
                ));
            }
            Ok(text)
        })
    }

    fn project<'a>(&'a self, project: &'a str) -> LocalFuture<'a, Result<ProjectInfo, ApiError>> {
        Box::pin(self.project_info(project))
    }

    fn branch_exists<'a>(
        &'a self,
        project: &'a str,
        branch: &'a str,
    ) -> LocalFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let path = format!(
                "projects/{}/repository/branches/{}",
                path_segment(project)?,
                path_segment(branch)?
            );
            match self.get_json(&path, &[]).await {
                Ok(_) => Ok(true),
                Err(ApiError::NotFound(_)) => Ok(false),
                Err(err) => Err(err),
            }
        })
    }

    fn create_note<'a>(
        &'a self,
        target: &'a NoteTarget,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let path = format!("{}/notes", Self::noteable_path(target)?);
            let note = self
                .post_json(&path, json!({ "body": neutralize_quick_actions(body) }))
                .await?;
            self.note_url(target, &note).await
        })
    }

    fn reply_to_discussion<'a>(
        &'a self,
        target: &'a NoteTarget,
        discussion_id: &'a str,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let path = format!(
                "{}/discussions/{}/notes",
                Self::noteable_path(target)?,
                path_segment(discussion_id)?
            );
            let note = self
                .post_json(&path, json!({ "body": neutralize_quick_actions(body) }))
                .await?;
            self.note_url(target, &note).await
        })
    }

    fn approve_mr<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
        sha: &'a str,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            if sha.is_empty() {
                // Without a sha GitLab would approve whatever the head is now.
                return Err(ApiError::Decode("refusing to approve without a sha".into()));
            }
            let path = format!("{}/approve", Self::mr_path(project, iid)?);
            self.post_json(&path, json!({ "sha": sha })).await?;
            Ok(())
        })
    }

    fn create_mr<'a>(
        &'a self,
        project: &'a str,
        mr: &'a NewMergeRequest,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let path = format!("projects/{}/merge_requests", path_segment(project)?);
            let created = self
                .post_json(
                    &path,
                    json!({
                        "source_branch": mr.source_branch,
                        "target_branch": mr.target_branch,
                        "title": strip_controls(&mr.title),
                        "description": neutralize_quick_actions(&mr.description),
                        "remove_source_branch": true,
                    }),
                )
                .await?;
            Ok(str_field(&created, "web_url", "merge_request")?.to_owned())
        })
    }
}

#[cfg(test)]
mod tests;
