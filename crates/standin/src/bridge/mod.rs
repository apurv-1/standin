//! The read-only bridge between research lane runs and the daemon.
//!
//! Owner: the harness and bridge engineer.
//!
//! Shape:
//! ```text
//! claude -p (research lane) --stdio MCP--> standin mcp-read --Unix socket--> daemon ReadTable
//! ```
//! - `client.rs` is the `standin mcp-read` process: a stdio MCP server that holds no tokens and
//!   forwards each tool call over the Unix socket.
//! - `server.rs` is the daemon side: it listens on the socket, checks the run token, and serves
//!   calls from `DaemonReadTable`, which implements `traits::ReadTable` and keeps the evidence
//!   ledger.
//!
//! Wire protocol on the socket: one JSON object per line. The client sends `BridgeRequest`, the
//! server answers with one `BridgeReply`. One connection may carry many calls in sequence.
//!
//! Arguments from the model are checked twice. `request_from_call` here refuses unknown fields,
//! wrong types and malformed ids before anything leaves the bridge process, and the daemon's table
//! refuses what policy does not allow, such as a project outside `gitlab.projects`.

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

use crate::model::{BridgeTool, ReadRequest, ReadResponse};

pub mod client;
pub mod server;

/// The MCP server name. Tools appear to Claude as `mcp__standin__<tool>`.
pub const SERVER_NAME: &str = "standin";
/// Environment variable with the socket path, set in the MCP config for the bridge process.
pub const SOCKET_ENV: &str = "STANDIN_BRIDGE_SOCKET";
/// Environment variable with the run token, set in the MCP config for the bridge process.
pub const TOKEN_ENV: &str = "STANDIN_BRIDGE_TOKEN";
/// A line on the socket longer than this is refused.
pub const MAX_LINE_BYTES: usize = 64 * 1024;
/// Tool results are cut to this many bytes before they go back to the model.
pub const MAX_RESULT_BYTES: usize = 48 * 1024;
/// The file name of a run's MCP config inside its run directory.
pub const MCP_CONFIG_FILE: &str = "mcp.json";

/// Longest free text argument (a search query), in characters.
const MAX_QUERY_CHARS: usize = 500;
/// Longest path or ref argument, in characters.
const MAX_PATH_CHARS: usize = 1000;
/// Largest `count` or `limit` a model may ask for. The daemon caps each tool lower.
const MAX_COUNT: u64 = 1000;

/// One call from the bridge process to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeRequest {
    /// The run token from `ReadTable::open_run`.
    pub token: String,
    pub request: ReadRequest,
}

/// The daemon's answer to one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BridgeReply {
    Ok {
        response: ReadResponse,
    },
    /// The error text goes back to the model as a tool error.
    Error {
        message: String,
    },
}

/// An MCP tool definition for `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: serde_json::Value,
}

fn string_prop(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn integer_prop(description: &str, minimum: u64, maximum: u64) -> Value {
    json!({ "type": "integer", "description": description, "minimum": minimum, "maximum": maximum })
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

const PROJECT_DOC: &str = "GitLab project path such as \"group/sub/repo\", or its numeric id.";
const CHANNEL_DOC: &str = "Slack channel id such as \"C0123ABC\" (not the channel name).";

/// The description and input schema of one tool.
fn definition(tool: BridgeTool) -> (&'static str, Value) {
    match tool {
        BridgeTool::SlackSearch => (
            "Search Slack messages the owner can see. Uses Slack search syntax, for example \
             `deploy in:#ops after:2026-01-01` or `from:@alice error`. Returns the newest matches \
             with channel, author, time and permalink.",
            object_schema(
                json!({
                    "query": string_prop("Slack search query."),
                    "count": integer_prop("How many matches to return. Default 20, at most 50.", 1, 50),
                }),
                &["query"],
            ),
        ),
        BridgeTool::SlackThread => (
            "Read a whole Slack thread, oldest message first, with author names resolved.",
            object_schema(
                json!({
                    "channel": string_prop(CHANNEL_DOC),
                    "thread_ts": string_prop("Timestamp of the thread's first message, such as \"1712345678.123456\"."),
                }),
                &["channel", "thread_ts"],
            ),
        ),
        BridgeTool::SlackChannelHistory => (
            "Read recent messages of a Slack channel, oldest first. Use before_ts to page back.",
            object_schema(
                json!({
                    "channel": string_prop(CHANNEL_DOC),
                    "before_ts": string_prop("Only messages older than this timestamp. Omit for the newest."),
                    "limit": integer_prop("How many messages. Default 30, at most 100.", 1, 100),
                }),
                &["channel"],
            ),
        ),
        BridgeTool::GitlabSearchMrs => (
            "Search GitLab merge requests by text in title and description.",
            object_schema(
                json!({
                    "query": string_prop("Words to search for."),
                    "project": string_prop("Limit the search to this project. Omit to search every allowed project."),
                }),
                &["query"],
            ),
        ),
        BridgeTool::GitlabMr => (
            "Read one GitLab merge request: title, description, branches, head commit, pipeline \
             status, changed files and their diffs.",
            object_schema(
                json!({
                    "project": string_prop(PROJECT_DOC),
                    "iid": integer_prop("The merge request number shown after \"!\".", 1, u64::from(u32::MAX)),
                }),
                &["project", "iid"],
            ),
        ),
        BridgeTool::GitlabMrDiscussions => (
            "Read every discussion of a GitLab merge request, with resolved state, file and line \
             of diff notes, and authors.",
            object_schema(
                json!({
                    "project": string_prop(PROJECT_DOC),
                    "iid": integer_prop("The merge request number shown after \"!\".", 1, u64::from(u32::MAX)),
                }),
                &["project", "iid"],
            ),
        ),
        BridgeTool::GitlabFile => (
            "Read a file from a GitLab repository at a branch, tag or commit.",
            object_schema(
                json!({
                    "project": string_prop(PROJECT_DOC),
                    "path": string_prop("File path inside the repository, such as \"src/main.rs\"."),
                    "git_ref": string_prop("Branch, tag or commit sha. Omit for the default branch."),
                }),
                &["project", "path"],
            ),
        ),
        BridgeTool::GitlabJobLog => (
            "Read the end of a GitLab CI job log.",
            object_schema(
                json!({
                    "project": string_prop(PROJECT_DOC),
                    "job_id": integer_prop("Numeric id of the job.", 1, u64::MAX),
                }),
                &["project", "job_id"],
            ),
        ),
    }
}

/// The tool definitions the bridge lists, one per `BridgeTool`, with JSON Schemas that match the
/// `ReadRequest` arguments.
pub fn tool_definitions() -> Vec<McpTool> {
    BridgeTool::ALL
        .iter()
        .map(|&tool| {
            let (description, input_schema) = definition(tool);
            McpTool {
                name: tool.name().to_owned(),
                description: description.to_owned(),
                input_schema,
            }
        })
        .collect()
}

static CHANNEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[CDG][A-Z0-9]{2,30}$").expect("valid regex"));
static TS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,12}\.[0-9]{1,8}$").expect("valid regex"));
static PROJECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[0-9]{1,18}|[A-Za-z0-9_.][A-Za-z0-9_.\-]*(?:/[A-Za-z0-9_.][A-Za-z0-9_.\-]*)*)$",
    )
    .expect("valid regex")
});

/// Reads the arguments of one call, refusing unknown fields, wrong types and malformed ids.
struct Args<'a> {
    tool: BridgeTool,
    map: &'a Map<String, Value>,
}

impl<'a> Args<'a> {
    fn new(tool: BridgeTool, args: &'a Value, known: &[&str]) -> Result<Args<'a>, String> {
        static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
        let map = match args {
            Value::Object(map) => map,
            Value::Null => &EMPTY,
            _ => return Err(format!("{}: arguments must be an object", tool.name())),
        };
        if let Some(unknown) = map.keys().find(|key| !known.contains(&key.as_str())) {
            return Err(format!(
                "{}: unknown argument \"{}\"; expected {}",
                tool.name(),
                unknown.chars().take(40).collect::<String>(),
                known.join(", ")
            ));
        }
        Ok(Args { tool, map })
    }

    /// A present, non-null value.
    fn value(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key).filter(|v| !v.is_null())
    }

    fn fail(&self, key: &str, why: &str) -> String {
        format!("{}: \"{key}\" {why}", self.tool.name())
    }

    fn opt_string(&self, key: &str, max_chars: usize) -> Result<Option<String>, String> {
        let Some(value) = self.value(key) else {
            return Ok(None);
        };
        let Some(text) = value.as_str() else {
            return Err(self.fail(key, "must be a string"));
        };
        let text = text.trim();
        if text.is_empty() {
            return Err(self.fail(key, "must not be empty"));
        }
        if text.chars().count() > max_chars {
            return Err(self.fail(key, &format!("must be at most {max_chars} characters")));
        }
        if text.chars().any(char::is_control) {
            return Err(self.fail(key, "must not contain control characters"));
        }
        Ok(Some(text.to_owned()))
    }

    fn string(&self, key: &str, max_chars: usize) -> Result<String, String> {
        self.opt_string(key, max_chars)?
            .ok_or_else(|| self.fail(key, "is required"))
    }

    fn matching(&self, key: &str, re: &Regex, what: &str) -> Result<Option<String>, String> {
        match self.opt_string(key, MAX_PATH_CHARS)? {
            Some(text) if re.is_match(&text) => Ok(Some(text)),
            Some(_) => Err(self.fail(key, &format!("must be {what}"))),
            None => Ok(None),
        }
    }

    fn channel(&self, key: &str) -> Result<String, String> {
        self.matching(key, &CHANNEL_RE, "a channel id such as C0123ABC")?
            .ok_or_else(|| self.fail(key, "is required"))
    }

    fn opt_ts(&self, key: &str) -> Result<Option<String>, String> {
        self.matching(key, &TS_RE, "a Slack timestamp such as 1712345678.123456")
    }

    fn opt_project(&self, key: &str) -> Result<Option<String>, String> {
        let project = self.matching(key, &PROJECT_RE, "a project path or numeric id")?;
        if project
            .as_deref()
            .is_some_and(|p| p.split('/').any(|part| part == "." || part == ".."))
        {
            return Err(self.fail(key, "must not contain . or .. segments"));
        }
        Ok(project)
    }

    fn project(&self, key: &str) -> Result<String, String> {
        self.opt_project(key)?
            .ok_or_else(|| self.fail(key, "is required"))
    }

    /// An integer, also accepted as a string of digits, because models sometimes quote numbers.
    fn opt_u64(&self, key: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
        let Some(value) = self.value(key) else {
            return Ok(None);
        };
        let number = match value {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        };
        match number {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(self.fail(key, &format!("must be a whole number from {min} to {max}"))),
        }
    }

    fn u64(&self, key: &str) -> Result<u64, String> {
        self.opt_u64(key, 1, u64::MAX)?
            .ok_or_else(|| self.fail(key, "is required"))
    }

    fn opt_count(&self, key: &str) -> Result<Option<u32>, String> {
        Ok(self
            .opt_u64(key, 1, MAX_COUNT)?
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX)))
    }
}

/// Builds a `ReadRequest` from an MCP `tools/call` name and arguments.
pub fn request_from_call(
    tool: BridgeTool,
    args: &serde_json::Value,
) -> Result<ReadRequest, String> {
    let known: &[&str] = match tool {
        BridgeTool::SlackSearch => &["query", "count"],
        BridgeTool::SlackThread => &["channel", "thread_ts"],
        BridgeTool::SlackChannelHistory => &["channel", "before_ts", "limit"],
        BridgeTool::GitlabSearchMrs => &["query", "project"],
        BridgeTool::GitlabMr | BridgeTool::GitlabMrDiscussions => &["project", "iid"],
        BridgeTool::GitlabFile => &["project", "path", "git_ref"],
        BridgeTool::GitlabJobLog => &["project", "job_id"],
    };
    let a = Args::new(tool, args, known)?;
    Ok(match tool {
        BridgeTool::SlackSearch => ReadRequest::SlackSearch {
            query: a.string("query", MAX_QUERY_CHARS)?,
            count: a.opt_count("count")?,
        },
        BridgeTool::SlackThread => ReadRequest::SlackThread {
            channel: a.channel("channel")?,
            thread_ts: a
                .opt_ts("thread_ts")?
                .ok_or_else(|| a.fail("thread_ts", "is required"))?,
        },
        BridgeTool::SlackChannelHistory => ReadRequest::SlackChannelHistory {
            channel: a.channel("channel")?,
            before_ts: a.opt_ts("before_ts")?,
            limit: a.opt_count("limit")?,
        },
        BridgeTool::GitlabSearchMrs => ReadRequest::GitlabSearchMrs {
            query: a.string("query", MAX_QUERY_CHARS)?,
            project: a.opt_project("project")?,
        },
        BridgeTool::GitlabMr => ReadRequest::GitlabMr {
            project: a.project("project")?,
            iid: a.u64("iid")?,
        },
        BridgeTool::GitlabMrDiscussions => ReadRequest::GitlabMrDiscussions {
            project: a.project("project")?,
            iid: a.u64("iid")?,
        },
        BridgeTool::GitlabFile => ReadRequest::GitlabFile {
            project: a.project("project")?,
            path: a.string("path", MAX_PATH_CHARS)?,
            git_ref: a.opt_string("git_ref", MAX_PATH_CHARS)?,
        },
        BridgeTool::GitlabJobLog => ReadRequest::GitlabJobLog {
            project: a.project("project")?,
            job_id: a.u64("job_id")?,
        },
    })
}

/// The `--mcp-config` JSON for one research lane run: starts `<exe> mcp-read` with the socket path
/// and run token in its environment and nothing else.
pub fn mcp_config(exe: &Path, socket: &Path, token: &str) -> serde_json::Value {
    json!({
        "mcpServers": {
            SERVER_NAME: {
                "type": "stdio",
                "command": exe.to_string_lossy(),
                "args": ["mcp-read"],
                "env": {
                    SOCKET_ENV: socket.to_string_lossy(),
                    TOKEN_ENV: token,
                }
            }
        }
    })
}

/// Writes the MCP config for a run into `run_dir` with mode 0600 and returns its path.
/// Paths that are not UTF-8 cannot be written into JSON faithfully and are refused.
pub fn write_mcp_config(
    run_dir: &Path,
    exe: &Path,
    socket: &Path,
    token: &str,
) -> std::io::Result<PathBuf> {
    for path in [exe, socket] {
        if path.to_str().is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("path is not UTF-8: {}", path.to_string_lossy()),
            ));
        }
    }
    let path = run_dir.join(MCP_CONFIG_FILE);
    let text = serde_json::to_vec_pretty(&mcp_config(exe, socket, token))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    // `mode` only applies to a new file; tighten an old one too.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(&text)?;
    file.sync_all()?;
    Ok(path)
}

/// One line read with a size cap.
#[derive(Debug, PartialEq, Eq)]
pub enum CappedLine {
    /// A line without its newline. The last line of a stream may lack one.
    Line(String),
    /// A line longer than the cap. It was read to its end and dropped.
    TooLong,
    /// End of stream.
    Eof,
}

/// Reads one `\n`-terminated line of at most `cap` bytes. A longer line is consumed to its end and
/// reported as `TooLong`, so the stream stays in step. Invalid UTF-8 is replaced.
pub async fn read_capped_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> std::io::Result<CappedLine> {
    let mut buf = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let n = (&mut *reader)
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(CappedLine::Eof);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        return Ok(CappedLine::Line(String::from_utf8_lossy(&buf).into_owned()));
    }
    if buf.len() <= cap {
        // End of stream without a newline.
        return Ok(CappedLine::Line(String::from_utf8_lossy(&buf).into_owned()));
    }
    // Too long: skip to the end of the line in bounded pieces.
    loop {
        let skipped = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(CappedLine::TooLong);
            }
            match available.iter().position(|&b| b == b'\n') {
                Some(at) => {
                    reader.consume(at + 1);
                    return Ok(CappedLine::TooLong);
                }
                None => available.len(),
            }
        };
        reader.consume(skipped);
    }
}

/// Cuts text to at most `max_bytes` on a character boundary. Returns the text and whether it was
/// cut.
pub fn cut_to(text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut text = text;
    text.truncate(end);
    (text, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_config_starts_the_bridge_with_its_token() {
        let config = mcp_config(Path::new("/bin/standin"), Path::new("/s/bridge.sock"), "t1");
        let server = &config["mcpServers"][SERVER_NAME];
        assert_eq!(server["type"], "stdio");
        assert_eq!(server["command"], "/bin/standin");
        assert_eq!(server["args"][0], "mcp-read");
        assert_eq!(server["env"][TOKEN_ENV], "t1");
        assert_eq!(server["env"][SOCKET_ENV], "/s/bridge.sock");
        assert_eq!(server["env"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn replies_are_tagged() {
        let reply = BridgeReply::Error {
            message: "no".into(),
        };
        let json = serde_json::to_value(&reply).unwrap();
        assert_eq!(json["status"], "error");
    }

    #[test]
    fn the_config_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        // An old file with wide permissions gets tightened.
        let old = dir.path().join(MCP_CONFIG_FILE);
        std::fs::write(&old, "old").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        let path = write_mcp_config(
            dir.path(),
            Path::new("/bin/standin"),
            Path::new("/s.sock"),
            "tok",
        )
        .unwrap();
        assert_eq!(path, old);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["mcpServers"][SERVER_NAME]["env"][TOKEN_ENV], "tok");
    }

    #[test]
    fn non_utf8_paths_are_refused() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new(std::ffi::OsStr::from_bytes(b"/bin/\xff"));
        assert!(write_mcp_config(dir.path(), exe, Path::new("/s"), "t").is_err());
    }

    #[test]
    fn every_tool_has_a_definition_with_an_object_schema() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), BridgeTool::ALL.len());
        for (def, tool) in defs.iter().zip(BridgeTool::ALL) {
            assert_eq!(def.name, tool.name());
            assert!(!def.description.is_empty());
            assert_eq!(def.input_schema["type"], "object");
            assert_eq!(def.input_schema["additionalProperties"], false);
            // Every required field is a declared property.
            for required in def.input_schema["required"].as_array().unwrap() {
                let key = required.as_str().unwrap();
                assert!(def.input_schema["properties"].get(key).is_some(), "{key}");
            }
        }
        let json = serde_json::to_value(&defs[0]).unwrap();
        assert!(json.get("inputSchema").is_some());
    }

    #[test]
    fn schemas_and_parsing_agree_on_field_names() {
        for def in tool_definitions() {
            let tool = BridgeTool::from_name(&def.name).unwrap();
            for key in def.input_schema["properties"].as_object().unwrap().keys() {
                // A declared field must never be refused as unknown.
                let err = request_from_call(tool, &json!({ key: null }))
                    .err()
                    .unwrap_or_default();
                assert!(!err.contains("unknown argument"), "{}: {err}", def.name);
            }
        }
    }

    #[test]
    fn good_calls_become_requests() {
        let cases = [
            (
                BridgeTool::SlackSearch,
                json!({"query": " deploy failed ", "count": 5}),
                ReadRequest::SlackSearch {
                    query: "deploy failed".into(),
                    count: Some(5),
                },
            ),
            (
                BridgeTool::SlackThread,
                json!({"channel": "C0123ABC", "thread_ts": "1712345678.123456"}),
                ReadRequest::SlackThread {
                    channel: "C0123ABC".into(),
                    thread_ts: "1712345678.123456".into(),
                },
            ),
            (
                BridgeTool::SlackChannelHistory,
                json!({"channel": "G01", "limit": "40", "before_ts": null}),
                ReadRequest::SlackChannelHistory {
                    channel: "G01".into(),
                    before_ts: None,
                    limit: Some(40),
                },
            ),
            (
                BridgeTool::GitlabSearchMrs,
                json!({"query": "flaky test"}),
                ReadRequest::GitlabSearchMrs {
                    query: "flaky test".into(),
                    project: None,
                },
            ),
            (
                BridgeTool::GitlabMr,
                json!({"project": "group/sub/repo.js", "iid": "12"}),
                ReadRequest::GitlabMr {
                    project: "group/sub/repo.js".into(),
                    iid: 12,
                },
            ),
            (
                BridgeTool::GitlabMrDiscussions,
                json!({"project": "42", "iid": 3}),
                ReadRequest::GitlabMrDiscussions {
                    project: "42".into(),
                    iid: 3,
                },
            ),
            (
                BridgeTool::GitlabFile,
                json!({"project": "g/r", "path": "src/a b.rs", "git_ref": "feature/x"}),
                ReadRequest::GitlabFile {
                    project: "g/r".into(),
                    path: "src/a b.rs".into(),
                    git_ref: Some("feature/x".into()),
                },
            ),
            (
                BridgeTool::GitlabJobLog,
                json!({"project": "g/r", "job_id": 987654321}),
                ReadRequest::GitlabJobLog {
                    project: "g/r".into(),
                    job_id: 987654321,
                },
            ),
        ];
        for (tool, args, expected) in cases {
            assert_eq!(request_from_call(tool, &args), Ok(expected), "{args}");
        }
    }

    #[test]
    fn bad_calls_are_refused_with_a_reason() {
        let cases = [
            (BridgeTool::SlackSearch, json!({}), "is required"),
            (BridgeTool::SlackSearch, Value::Null, "is required"),
            (BridgeTool::SlackSearch, json!([1]), "must be an object"),
            (
                BridgeTool::SlackSearch,
                json!({"query": "  "}),
                "must not be empty",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": 5}),
                "must be a string",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": "x", "count": 0}),
                "whole number",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": "x", "count": -1}),
                "whole number",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": "x", "count": 2.5}),
                "whole number",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": "x".repeat(501)}),
                "at most",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": "a\u{0}b"}),
                "control",
            ),
            (
                BridgeTool::SlackSearch,
                json!({"query": "x", "token": "t"}),
                "unknown argument",
            ),
            (
                BridgeTool::SlackThread,
                json!({"channel": "#general", "thread_ts": "1.2"}),
                "channel id",
            ),
            (
                BridgeTool::SlackThread,
                json!({"channel": "C01", "thread_ts": "yesterday"}),
                "timestamp",
            ),
            (
                BridgeTool::SlackThread,
                json!({"channel": "C01"}),
                "thread_ts\" is required",
            ),
            (
                BridgeTool::GitlabMr,
                json!({"project": "../etc", "iid": 1}),
                "project",
            ),
            (
                BridgeTool::GitlabMr,
                json!({"project": "g/../r", "iid": 1}),
                "..",
            ),
            (
                BridgeTool::GitlabMr,
                json!({"project": "g/r?x=1", "iid": 1}),
                "project path",
            ),
            (
                BridgeTool::GitlabMr,
                json!({"project": "g/r", "iid": 0}),
                "whole number",
            ),
            (
                BridgeTool::GitlabMr,
                json!({"project": "g/r"}),
                "iid\" is required",
            ),
            (
                BridgeTool::GitlabJobLog,
                json!({"project": "/g/r", "job_id": 1}),
                "project path",
            ),
        ];
        for (tool, args, why) in cases {
            let err = request_from_call(tool, &args).unwrap_err();
            assert!(err.contains(why), "{args}: {err}");
            assert!(err.starts_with(tool.name()), "{err}");
        }
    }

    #[tokio::test]
    async fn capped_lines_skip_long_lines_and_stay_in_step() {
        let input = b"short\nthis line is too long\nnext\nlast".as_slice();
        let mut reader = tokio::io::BufReader::with_capacity(4, input);
        assert_eq!(
            read_capped_line(&mut reader, 8).await.unwrap(),
            CappedLine::Line("short".into())
        );
        assert_eq!(
            read_capped_line(&mut reader, 8).await.unwrap(),
            CappedLine::TooLong
        );
        assert_eq!(
            read_capped_line(&mut reader, 8).await.unwrap(),
            CappedLine::Line("next".into())
        );
        assert_eq!(
            read_capped_line(&mut reader, 8).await.unwrap(),
            CappedLine::Line("last".into())
        );
        assert_eq!(
            read_capped_line(&mut reader, 8).await.unwrap(),
            CappedLine::Eof
        );
    }

    #[test]
    fn cutting_respects_characters() {
        assert_eq!(cut_to("hello".into(), 10), ("hello".into(), false));
        assert_eq!(cut_to("hello".into(), 3), ("hel".into(), true));
        // "é" is two bytes; a cut in its middle moves back.
        assert_eq!(cut_to("aé".into(), 2), ("a".into(), true));
    }
}
