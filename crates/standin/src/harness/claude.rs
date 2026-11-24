//! The Claude Code harness: `claude -p` children.
//!
//! Owner: the harness and bridge engineer.
//! Implements `traits::Harness` with `ClaudeHarness`.
//!
//! Each run, ported from v1 `src/agent.ts` and changed for v2:
//! - `claude -p --model <m> --effort <e> --output-format stream-json --verbose
//!   --json-schema <schema> --max-budget-usd <usd>`, plus `--resume <id>` for a resumed session.
//!   Sessions persist (no `--no-session-persistence`), because resuming needs them.
//! - Owner lane adds `--settings <json>` that turns on the sandbox with writes allowed only in the
//!   cwd, denies reads of standin's home and the credential folders to the shell and the file
//!   tools, and allows edits only inside the cwd. It also adds `--permission-mode acceptEdits`,
//!   and `--allowedTools` and `--disallowedTools` from the grant.
//! - Research lane adds `--setting-sources "" --strict-mcp-config --tools ""
//!   --mcp-config <file> --allowedTools <each bridge tool>`.
//! - The prompt goes in on stdin, never in argv.
//! - The environment is scrubbed: only `ENV_ALLOWLIST` variables pass, so no Slack or GitLab token
//!   reaches a child. `STANDIN_CLAUDE_BIN` overrides the binary for tests and development.
//! - The child leads its own process group, so the shell commands, subagents and MCP servers it
//!   starts are stopped with it.
//! - Output is read line by line: the init line, assistant tool uses (recorded as
//!   `ToolCallRecord`s), and the final `result` line with `session_id`, `total_cost_usd`,
//!   `num_turns`, `is_error` and `structured_output`. A stdout line longer than `MAX_LINE_BYTES` is
//!   dropped. After `MAX_OUTPUT_BYTES` in total only the result line is still taken, so a long run
//!   never loses it. Only the last `STDERR_TAIL_BYTES` of stderr are kept.
//! - The init line is checked against the grant before the model gets far. An owner run whose
//!   init lists connector tools the grant does not cover (a connector that connected after the
//!   startup probe) is stopped at once and started again with those tools denied; the harness
//!   remembers them, so later runs deny them from the start. A research run with anything other
//!   than the bridge is stopped and fails, and so is one whose bridge did not connect, because it
//!   could not do any research.
//! - Timeout or drop of the future: SIGTERM to the group, then SIGKILL after `KILL_GRACE`.
//! - Failures map to `HarnessError`; a failed run still reports the cost it used. A run that ended
//!   without a result line (killed at its timeout, or exited early) reports its whole budget,
//!   because the real figure is unknown and the daily cap must not undercount.
//! - A resume of an unknown session maps to `HarnessError::SessionGone`, so the caller starts a
//!   fresh session with a new context pack.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};

use super::tools::{init_from_value, is_connector_tool, is_read_tool};
use crate::bridge::SERVER_NAME;
use crate::model::{BridgeTool, HarnessKind, RunRequest, RunResult, ToolCallRecord, ToolGrant};
use crate::traits::{Harness, HarnessError, HarnessInit, LocalFuture};

/// Overrides the `claude` binary.
pub const BIN_ENV: &str = "STANDIN_CLAUDE_BIN";
/// A stuck child gets this long after SIGTERM before SIGKILL.
/// The setting sources an owner lane run and the startup probe load: the owner's user settings
/// only, never the project or local settings of a checked out repository.
pub const OWNER_SETTING_SOURCES: &str = "user";
pub const KILL_GRACE: Duration = Duration::from_secs(5);
/// Caps what the stream state keeps from stdout, so a runaway child cannot fill memory. Past it,
/// only the result line is still taken.
pub const MAX_OUTPUT_BYTES: usize = 20 * 1024 * 1024;
/// The longest stdout line that is parsed. Longer lines are dropped.
pub const MAX_LINE_BYTES: usize = 20 * 1024 * 1024;
/// How much of the end of stderr is kept for error messages.
pub const STDERR_TAIL_BYTES: usize = 16 * 1024;
/// How long `probe` waits for the init line.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(90);
/// After the child exits, how long to wait for its pipes to close. A grandchild that keeps them
/// open must not hold the run.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);
/// Error text is cut to this many characters, from the end.
const TAIL_CHARS: usize = 500;
/// Built-in tools Claude Code may list in a research run even with `--tools ""`: the one that
/// returns `--json-schema` output, and the read-only MCP resource tools it adds when an MCP server
/// is configured. None of them can write.
const RESEARCH_EXTRA_TOOLS: &[&str] = &[
    "StructuredOutput",
    "ListMcpResourcesTool",
    "ReadMcpResourceTool",
];
/// Variables that pass into a child. Everything else is dropped.
pub const ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "TERM",
    "CLAUDE_CONFIG_DIR",
    "ANTHROPIC_CONFIG_DIR",
];

/// Runs `claude -p` children.
/// The `claude` binary to start: `STANDIN_CLAUDE_BIN` when set, else `claude_bin` from
/// config.toml, else `claude` on `PATH`.
pub fn resolve_bin(env_bin: Option<OsString>, config_bin: Option<&Path>) -> PathBuf {
    env_bin
        .filter(|bin| !bin.is_empty())
        .map(PathBuf::from)
        .or_else(|| config_bin.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("claude"))
}

#[derive(Debug, Clone)]
pub struct ClaudeHarness {
    /// The `claude` binary.
    pub bin: PathBuf,
    /// The scrubbed environment every child gets.
    pub env: Vec<(OsString, OsString)>,
    /// Time between SIGTERM and SIGKILL. `KILL_GRACE` outside tests.
    pub kill_grace: Duration,
    /// Connector tools that showed up in a run's init line after the startup probe. Owner runs
    /// deny the ones their grant does not cover from the start.
    learned_connectors: RefCell<Vec<String>>,
}

impl ClaudeHarness {
    pub fn new(bin: PathBuf, env: Vec<(OsString, OsString)>) -> ClaudeHarness {
        ClaudeHarness {
            bin,
            env,
            kill_grace: KILL_GRACE,
            learned_connectors: RefCell::new(Vec::new()),
        }
    }

    /// Remembers connector tools a run's init line listed, for later runs.
    fn learn_connectors(&self, tools: &[String]) {
        let mut learned = self.learned_connectors.borrow_mut();
        for tool in tools {
            if !learned.contains(tool) {
                learned.push(tool.clone());
            }
        }
    }

    /// Adds the learned connector tools that `grant` must deny to its `--disallowedTools`.
    fn deny_learned(&self, grant: &mut ToolGrant) {
        if let ToolGrant::Owner {
            disallowed_tools,
            outside_reads,
            ..
        } = grant
        {
            for tool in self.learned_connectors.borrow().iter() {
                if must_deny_connector(tool, *outside_reads) && !disallowed_tools.contains(tool) {
                    disallowed_tools.push(tool.clone());
                }
            }
        }
    }

    /// Finds the binary with `resolve_bin` and scrubs the current environment.
    pub fn from_env(config_bin: Option<&Path>) -> ClaudeHarness {
        let bin = resolve_bin(std::env::var_os(BIN_ENV), config_bin);
        ClaudeHarness::new(bin, scrub_env(std::env::vars_os()))
    }

    fn command(&self, args: &[String], cwd: &Path) -> Command {
        let mut command = Command::new(&self.bin);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // The child leads a new process group, so the whole tree can be signalled at once.
            .process_group(0);
        command
    }

    fn spawn(&self, args: &[String], cwd: &Path) -> Result<GroupGuard, HarnessError> {
        let child = self
            .command(args, cwd)
            .spawn()
            .map_err(|err| HarnessError::Spawn(format!("{}: {err}", self.bin.to_string_lossy())))?;
        Ok(GroupGuard::new(child, self.kill_grace))
    }
}

/// Where Claude keeps its transcripts: `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`.
/// `env` returns the value of a variable, or `None` when it is unset or empty.
pub fn projects_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let config_dir = env("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|home| Path::new(&home).join(".claude")))?;
    Some(config_dir.join("projects"))
}

/// The folder Claude keeps a working directory's transcripts in, under `projects_dir`. Claude
/// turns every character that is not an ASCII letter or digit into `-`. It shortens names longer
/// than 200 characters and adds a hash, which this does not reproduce.
pub fn transcript_dir_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Keeps only `ENV_ALLOWLIST` variables.
pub fn scrub_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    vars.filter(|(key, _)| key.to_str().is_some_and(|key| ENV_ALLOWLIST.contains(&key)))
        .collect()
}

/// The full tool names of the bridge, as `--allowedTools` lists them for the research lane.
pub fn bridge_tool_names() -> Vec<String> {
    BridgeTool::ALL
        .iter()
        .map(|tool| format!("mcp__{SERVER_NAME}__{}", tool.name()))
        .collect()
}

/// The full argument list for a run. The prompt is not in it.
///
/// List flags get one comma-separated value, so a variadic flag can never swallow the next one.
pub fn build_args(request: &RunRequest) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p".into(),
        "--model".into(),
        request.model.model.clone(),
        "--effort".into(),
        request.model.effort.as_arg().into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--json-schema".into(),
        request.output_schema.to_string(),
        "--max-budget-usd".into(),
        format_usd(request.budget_usd),
    ];
    if let Some(session) = &request.resume {
        args.push("--resume".into());
        args.push(session.clone());
    }
    match &request.grant {
        ToolGrant::Owner {
            allowed_tools,
            disallowed_tools,
            writable_dir,
            deny_read,
            shell_deny_read,
            shell_allow_read,
            outside_reads,
        } => {
            // Only the owner's own user settings load. Project and local settings come from the
            // checked out repository, which other people write, and could add hooks, allow rules
            // or MCP servers.
            args.push("--setting-sources".into());
            args.push(OWNER_SETTING_SOURCES.into());
            args.push("--settings".into());
            let settings = owner_settings(&OwnerSettings {
                writable_dir,
                deny_read,
                shell_deny_read,
                shell_allow_read,
                outside_reads: *outside_reads,
            });
            args.push(settings.to_string());
            args.push("--permission-mode".into());
            args.push("acceptEdits".into());
            if !allowed_tools.is_empty() {
                args.push("--allowedTools".into());
                args.push(allowed_tools.join(","));
            }
            if !disallowed_tools.is_empty() {
                args.push("--disallowedTools".into());
                args.push(disallowed_tools.join(","));
            }
        }
        ToolGrant::Research { mcp_config } => {
            args.extend([
                "--setting-sources".into(),
                String::new(),
                "--strict-mcp-config".into(),
                "--tools".into(),
                String::new(),
                "--mcp-config".into(),
                mcp_config.to_string_lossy().into_owned(),
                "--allowedTools".into(),
                bridge_tool_names().join(","),
            ]);
        }
    }
    args
}

/// The arguments for `probe`: the owner's setup, no tools needed, no session left behind.
pub fn probe_args() -> Vec<String> {
    [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--max-turns",
        "1",
        "--no-session-persistence",
        "--setting-sources",
        OWNER_SETTING_SOURCES,
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect()
}

/// A budget as the CLI reads it: plain decimal, never exponent notation, never negative.
fn format_usd(usd: f64) -> String {
    let usd = if usd.is_finite() && usd > 0.0 {
        usd
    } else {
        0.0
    };
    let text = format!("{usd:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// What the owner lane `--settings` JSON is built from: the fields of `ToolGrant::Owner`.
pub struct OwnerSettings<'a> {
    pub writable_dir: &'a Path,
    pub deny_read: &'a [PathBuf],
    pub shell_deny_read: &'a [PathBuf],
    pub shell_allow_read: &'a [PathBuf],
    pub outside_reads: bool,
}

/// The `--settings` JSON for the owner lane.
///
/// The sandbox wraps the shell: it may write only inside the working directory, which is
/// `writable_dir`, and `allowUnsandboxedCommands: false` removes the escape hatch that would let
/// a command ask to run outside the sandbox. `sandbox.filesystem.denyRead` keeps the shell out of
/// `deny_read` and `shell_deny_read`, and `allowRead` opens `shell_allow_read` again inside them.
///
/// Read, Edit and Write run in the CLI itself, outside the sandbox, so permission rules confine
/// them. `Edit(...)` rules cover every file-writing tool and `Read(...)` rules cover Read, Grep and
/// Glob. A deny rule beats every allow rule, including one in the owner's own settings, so each
/// `deny_read` path gets `Read` and `Edit` deny rules. Edits are allowed only inside
/// `writable_dir`, and `blockWritesOutsideWorkingDirectories` refuses them anywhere else even when
/// the owner's settings allow a bare `Edit`. Without `outside_reads`, WebFetch and WebSearch are
/// denied here too.
pub fn owner_settings(owner: &OwnerSettings<'_>) -> serde_json::Value {
    let mut deny: Vec<String> = Vec::new();
    for path in owner.deny_read {
        let path = rule_path(path);
        for tool in ["Read", "Edit"] {
            deny.push(format!("{tool}({path})"));
            deny.push(format!("{tool}({path}/**)"));
        }
    }
    if !owner.outside_reads {
        deny.extend(super::WEB_TOOLS.iter().map(|t| (*t).to_owned()));
    }
    let sandbox_deny: Vec<String> = owner
        .deny_read
        .iter()
        .chain(owner.shell_deny_read)
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let sandbox_allow: Vec<String> = owner
        .shell_allow_read
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    serde_json::json!({
        "sandbox": {
            "enabled": true,
            "autoAllowBashIfSandboxed": true,
            "allowUnsandboxedCommands": false,
            "filesystem": {
                "denyRead": sandbox_deny,
                "allowRead": sandbox_allow,
            },
        },
        "permissions": {
            "defaultMode": "acceptEdits",
            "additionalDirectories": [],
            "blockWritesOutsideWorkingDirectories": true,
            "allow": [format!("Edit({}/**)", rule_path(owner.writable_dir))],
            "deny": deny,
        },
    })
}

/// A path as a permission rule names it: `//` before an absolute path, `~/` kept as it is.
/// A rule path that starts with a single `/` would be read relative to the settings file.
fn rule_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if path.is_absolute() {
        format!("/{text}")
    } else {
        text.into_owned()
    }
}

/// True when an owner lane grant must deny this connector tool: every tool that is not a read,
/// and every tool at all when the run may not read outside the machine.
pub fn must_deny_connector(tool: &str, outside_reads: bool) -> bool {
    is_connector_tool(tool) && !(outside_reads && is_read_tool(tool))
}

/// What the stream told us so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamState {
    pub init: Option<HarnessInit>,
    pub tool_calls: Vec<ToolCallRecord>,
    /// The parsed final `result` line.
    pub result: Option<serde_json::Value>,
    /// Session id from the first line that carried one, in case the run dies before `result`.
    pub session_id: Option<String>,
    /// Tool use ids to their index in `tool_calls`, to mark failed calls from tool results.
    pub tool_use_ids: HashMap<String, usize>,
    /// Bytes of stdout fed so far. Past `MAX_OUTPUT_BYTES` only the result line is taken.
    pub bytes: usize,
}

/// Feeds one stdout line into the state. Lines that are not JSON are ignored.
pub fn feed_line(state: &mut StreamState, line: &str) {
    state.bytes = state.bytes.saturating_add(line.len() + 1);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return;
    };
    let kind = value.get("type").and_then(|t| t.as_str());
    if state.bytes > MAX_OUTPUT_BYTES && kind != Some("result") {
        return;
    }
    if state.session_id.is_none()
        && let Some(id) = value.get("session_id").and_then(|v| v.as_str())
    {
        state.session_id = Some(id.to_owned());
    }
    match kind {
        Some("system") => {
            if state.init.is_none() {
                state.init = init_from_value(&value);
            }
        }
        Some("assistant") => {
            for item in content_items(&value) {
                if item.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
                    continue;
                }
                let Some(name) = item.get("name").and_then(|n| n.as_str()) else {
                    continue;
                };
                state.tool_calls.push(ToolCallRecord {
                    name: name.to_owned(),
                    input: item
                        .get("input")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                    is_error: false,
                });
                if let Some(id) = item.get("id").and_then(|i| i.as_str()) {
                    state
                        .tool_use_ids
                        .insert(id.to_owned(), state.tool_calls.len() - 1);
                }
            }
        }
        Some("user") => {
            for item in content_items(&value) {
                if item.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                    continue;
                }
                let failed = item.get("is_error").and_then(|e| e.as_bool()) == Some(true);
                let index = item
                    .get("tool_use_id")
                    .and_then(|i| i.as_str())
                    .and_then(|id| state.tool_use_ids.get(id));
                if let (true, Some(&index)) = (failed, index)
                    && let Some(call) = state.tool_calls.get_mut(index)
                {
                    call.is_error = true;
                }
            }
        }
        // Only an object has a "type" field, so this is always an object.
        Some("result") => state.result = Some(value),
        _ => {}
    }
}

fn content_items(value: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    value
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
}

/// The last `TAIL_CHARS` characters of trimmed text.
fn tail(text: &str) -> String {
    let text = text.trim();
    let count = text.chars().count();
    text.chars()
        .skip(count.saturating_sub(TAIL_CHARS))
        .collect()
}

/// True when the CLI said it could not find the session to resume.
fn says_session_gone(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("no conversation found") || text.contains("session not found")
}

/// Turns the final state and exit code into the run's result or error.
pub fn finish(
    request: &RunRequest,
    state: StreamState,
    exit_code: Option<i32>,
    stderr_tail: &str,
    elapsed: Duration,
) -> Result<RunResult, HarnessError> {
    let result = state.result.unwrap_or(serde_json::Value::Null);
    let cost_usd = result
        .get("total_cost_usd")
        .and_then(|c| c.as_f64())
        .filter(|c| c.is_finite() && *c >= 0.0)
        .unwrap_or(0.0);
    let result_text = result.get("result").and_then(|r| r.as_str()).unwrap_or("");
    let is_error = result.get("is_error").and_then(|e| e.as_bool()) == Some(true);
    let reason = [
        result.get("subtype").and_then(|s| s.as_str()).unwrap_or(""),
        result
            .get("terminal_reason")
            .and_then(|s| s.as_str())
            .unwrap_or(""),
    ]
    .join(" ");

    let failed = exit_code != Some(0) || is_error;
    if failed {
        if let Some(session) = &request.resume
            && (says_session_gone(stderr_tail) || says_session_gone(result_text))
        {
            return Err(HarnessError::SessionGone(session.clone()));
        }
        if reason.contains("budget") {
            return Err(HarnessError::Budget {
                budget_usd: request.budget_usd,
                cost_usd,
            });
        }
        let detail = if !result_text.trim().is_empty() {
            result_text
        } else if !stderr_tail.trim().is_empty() {
            stderr_tail
        } else {
            reason.trim()
        };
        return Err(HarnessError::Exit {
            code: exit_code,
            tail: tail(detail),
            cost_usd,
        });
    }

    if result.is_null() {
        // The run ended without saying what it spent, so charge its whole budget.
        return Err(HarnessError::Output {
            detail: "the CLI exited without a result line".into(),
            cost_usd: request.budget_usd,
        });
    }
    let output = match result.get("structured_output") {
        Some(output) if output.is_object() => output.clone(),
        Some(serde_json::Value::Null) | None => {
            return Err(HarnessError::Output {
                detail: format!("no structured output: {}", tail(result_text)),
                cost_usd,
            });
        }
        Some(_) => {
            return Err(HarnessError::Output {
                detail: "structured output is not a JSON object".into(),
                cost_usd,
            });
        }
    };
    let session_id = result
        .get("session_id")
        .and_then(|s| s.as_str())
        .map(str::to_owned)
        .or(state.session_id)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HarnessError::Output {
            detail: "the result has no session id".into(),
            cost_usd,
        })?;
    let num_turns = result
        .get("num_turns")
        .and_then(|n| n.as_u64())
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
        .unwrap_or(0);
    Ok(RunResult {
        run_id: request.run_id,
        session_id,
        output,
        cost_usd,
        duration: elapsed,
        num_turns,
        tool_calls: state.tool_calls,
    })
}

/// The error for a run killed at its timeout. A killed run rarely printed its result line, so the
/// cost is the run's whole budget unless that line came, which keeps the daily cap conservative.
pub fn timed_out(request: &RunRequest, state: &StreamState) -> HarnessError {
    let reported = state
        .result
        .as_ref()
        .and_then(|r| r.get("total_cost_usd"))
        .and_then(|c| c.as_f64())
        .filter(|c| c.is_finite() && *c >= 0.0);
    HarnessError::Timeout {
        after: request.timeout,
        cost_usd: reported.unwrap_or(request.budget_usd),
        session_id: state.session_id.clone(),
    }
}

/// What the init line means for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitCheck {
    /// The tools fit the grant.
    Fits,
    /// An owner run lists connector tools its grant does not deny and must not have. The run is
    /// started again with them denied.
    DenyAndRetry(Vec<String>),
    /// The run must stop, for this reason.
    Refuse(String),
}

/// Checks the tools the CLI announced against the grant.
pub fn check_init(grant: &ToolGrant, init: &HarnessInit) -> InitCheck {
    match grant {
        ToolGrant::Owner {
            disallowed_tools,
            outside_reads,
            ..
        } => {
            let unexpected: Vec<String> = init
                .tools
                .iter()
                .filter(|tool| must_deny_connector(tool, *outside_reads))
                .filter(|tool| !disallowed_tools.contains(tool))
                .cloned()
                .collect();
            if unexpected.is_empty() {
                InitCheck::Fits
            } else {
                InitCheck::DenyAndRetry(unexpected)
            }
        }
        ToolGrant::Research { .. } => {
            let bridge = bridge_tool_names();
            let unexpected: Vec<&str> = init
                .tools
                .iter()
                .filter(|tool| {
                    !bridge.contains(tool) && !RESEARCH_EXTRA_TOOLS.contains(&tool.as_str())
                })
                .map(String::as_str)
                .collect();
            if !unexpected.is_empty() {
                return InitCheck::Refuse(format!(
                    "the research lane must only have bridge tools, but the CLI also offered: {}",
                    unexpected.join(", ")
                ));
            }
            let connected = init
                .mcp_servers
                .iter()
                .any(|(name, status)| name == SERVER_NAME && status == "connected");
            if connected {
                InitCheck::Fits
            } else {
                let status = init
                    .mcp_servers
                    .iter()
                    .find(|(name, _)| name == SERVER_NAME)
                    .map(|(_, status)| status.as_str())
                    .unwrap_or("missing");
                InitCheck::Refuse(format!(
                    "the standin bridge is not connected ({status}), so the run could not research"
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Child processes
// ---------------------------------------------------------------------------------------------

/// Sends `signal` to every process in group `pgid`, through `/bin/sh` so no unsafe code is needed.
/// Returns the signalling process, which tokio reaps when it is dropped.
fn signal_group(pgid: u32, signal: &str) -> std::io::Result<Child> {
    Command::new("/bin/sh")
        .args([
            "-c",
            r#"kill -s "$1" -- "-$2" 2>/dev/null; exit 0"#,
            "sh",
            signal,
            &pgid.to_string(),
        ])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Sends SIGTERM to the group now and SIGKILL after `grace`, from a background shell that outlives
/// this call. Used when the run future is dropped and cannot wait, so it uses std and needs no
/// runtime. The outer shell exits at once and is waited for, so no zombie is left. A group id is
/// not reused while any member lives, and the grace is short, so the late SIGKILL reaches only the
/// run's own processes.
fn stop_group_detached(pgid: u32, grace: Duration) -> std::io::Result<()> {
    std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"( kill -s TERM -- "-$1"; sleep "$2"; kill -s KILL -- "-$1" ) >/dev/null 2>&1 &"#,
            "sh",
            &pgid.to_string(),
            &format!("{:.3}", grace.as_secs_f64()),
        ])
        .env_clear()
        .env("PATH", "/bin:/usr/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .status()
        .map(|_| ())
}

/// Owns a child that leads its own process group. Dropping it stops the whole group: SIGTERM, then
/// SIGKILL after the grace period.
struct GroupGuard {
    child: Child,
    pgid: Option<u32>,
    grace: Duration,
    /// Set once the group is known to be handled, so drop does nothing.
    done: bool,
}

impl GroupGuard {
    fn new(child: Child, grace: Duration) -> GroupGuard {
        let pgid = child.id();
        GroupGuard {
            child,
            pgid,
            grace,
            done: false,
        }
    }

    /// SIGTERM to the group, wait up to the grace period for the leader, then SIGKILL the group.
    async fn stop(&mut self) {
        if let Some(pgid) = self.pgid
            && let Ok(mut kill) = signal_group(pgid, "TERM")
        {
            let _ = kill.wait().await;
        }
        let exited = tokio::time::timeout(self.grace, self.child.wait()).await;
        if let Some(pgid) = self.pgid
            && let Ok(mut kill) = signal_group(pgid, "KILL")
        {
            let _ = kill.wait().await;
        }
        if exited.is_err() {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        self.done = true;
    }

    /// After a normal exit of the leader, stops anything it left behind in its group.
    fn sweep_leftovers(&mut self) {
        if let Some(pgid) = self.pgid {
            let _ = stop_group_detached(pgid, self.grace);
        }
        self.done = true;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let stopped = match self.pgid {
            Some(pgid) => stop_group_detached(pgid, self.grace).is_ok(),
            None => false,
        };
        if !stopped {
            let _ = self.child.start_kill();
        }
    }
}

/// Writes the prompt and closes stdin. A child that exits without reading must not fail the run.
async fn write_stdin(stdin: Option<ChildStdin>, prompt: &[u8]) {
    if let Some(mut stdin) = stdin {
        let _ = stdin.write_all(prompt).await;
        let _ = stdin.shutdown().await;
    }
}

/// Reads stdout line by line into `on_line` until EOF, or until `on_line` returns false. A line
/// longer than `max_line` is read and dropped, so the child never blocks on a full pipe, and the
/// lines after it are still read. There is no cap on the total: the final result line must always
/// be read, however much the run printed before it. `feed_line` bounds what the state keeps.
async fn read_lines<R: AsyncRead + Unpin>(
    reader: Option<R>,
    max_line: usize,
    mut on_line: impl FnMut(&str) -> bool,
) {
    let Some(mut reader) = reader else {
        return;
    };
    let mut line: Vec<u8> = Vec::new();
    let mut overlong = false;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                if !overlong && !on_line(&String::from_utf8_lossy(&line)) {
                    return;
                }
                line.clear();
                overlong = false;
            } else if !overlong {
                if line.len() >= max_line {
                    overlong = true;
                    line.clear();
                } else {
                    line.push(byte);
                }
            }
        }
    }
    if !overlong && !line.is_empty() {
        on_line(&String::from_utf8_lossy(&line));
    }
}

/// Reads to EOF and keeps the last `keep` bytes.
async fn read_tail<R: AsyncRead + Unpin>(reader: Option<R>, keep: usize) -> String {
    let Some(mut reader) = reader else {
        return String::new();
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                kept.extend_from_slice(&chunk[..n]);
                if kept.len() > keep * 2 {
                    kept.drain(..kept.len() - keep);
                }
            }
        }
    }
    if kept.len() > keep {
        kept.drain(..kept.len() - keep);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// How a child run ended.
enum Ended {
    /// The leader exited.
    Exited(Option<ExitStatus>),
    /// The run hit its timeout.
    TimedOut,
    /// The init line showed tools wider than the grant, or a dead bridge.
    Refused(String),
    /// The init line showed connector tools an owner run must deny.
    Deny(Vec<String>),
}

impl Harness for ClaudeHarness {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn probe(&self, cwd: &Path) -> LocalFuture<'_, Result<HarnessInit, HarnessError>> {
        let cwd = cwd.to_path_buf();
        Box::pin(async move {
            let mut guard = self.spawn(&probe_args(), &cwd)?;
            let stdin = guard.child.stdin.take();
            let stdout = guard.child.stdout.take();
            let stderr = guard.child.stderr.take();
            let init: RefCell<Option<HarnessInit>> = RefCell::new(None);
            let errors = RefCell::new(String::new());

            let finished = {
                let out = async {
                    tokio::join!(
                        write_stdin(stdin, b"Reply with OK."),
                        read_lines(stdout, MAX_LINE_BYTES, |line| {
                            let parsed = super::tools::parse_init_line(line);
                            let found = parsed.is_some();
                            if found {
                                *init.borrow_mut() = parsed;
                            }
                            !found
                        }),
                    )
                };
                let err = async {
                    *errors.borrow_mut() = read_tail(stderr, STDERR_TAIL_BYTES).await;
                };
                tokio::time::timeout(PROBE_TIMEOUT, async {
                    tokio::pin!(out);
                    tokio::pin!(err);
                    tokio::select! {
                        _ = &mut out => {}
                        _ = guard.child.wait() => {
                            // The child may have printed its init line just before exiting.
                            let _ = tokio::time::timeout(DRAIN_AFTER_EXIT, &mut out).await;
                        }
                    }
                    if init.borrow().is_none() {
                        let _ = tokio::time::timeout(DRAIN_AFTER_EXIT, &mut err).await;
                    }
                })
                .await
                .is_ok()
            };
            // Never let the probe reach a model call: stop the group as soon as init is read.
            guard.stop().await;
            if let Some(init) = init.into_inner() {
                return Ok(init);
            }
            if !finished {
                return Err(HarnessError::Timeout {
                    after: PROBE_TIMEOUT,
                    cost_usd: 0.0,
                    session_id: None,
                });
            }
            Err(HarnessError::Spawn(format!(
                "the CLI printed no init line: {}",
                tail(&errors.into_inner())
            )))
        })
    }

    fn run(&self, request: RunRequest) -> LocalFuture<'_, Result<RunResult, HarnessError>> {
        Box::pin(async move {
            let mut request = request;
            self.deny_learned(&mut request.grant);
            let mut retried = false;
            loop {
                match self.run_once(&request).await {
                    Attempt::Done(result) => return result,
                    Attempt::DenyAndRetry(tools) => {
                        self.learn_connectors(&tools);
                        if retried {
                            return Err(HarnessError::Exit {
                                code: None,
                                tail: format!(
                                    "connector tools kept appearing after the startup probe, \
                                     even after a retry with the first ones denied: {}",
                                    tools.join(", ")
                                ),
                                cost_usd: 0.0,
                            });
                        }
                        tracing::info!(
                            tools = %tools.join(", "),
                            "connector tools appeared after the startup probe; running again with them denied"
                        );
                        retried = true;
                        self.deny_learned(&mut request.grant);
                    }
                }
            }
        })
    }
}

/// One start of the CLI for a run.
enum Attempt {
    Done(Result<RunResult, HarnessError>),
    /// The init line listed connector tools the grant must deny; start again with them denied.
    DenyAndRetry(Vec<String>),
}

impl ClaudeHarness {
    /// Starts the CLI once and follows the run to its end, or stops it at the init line.
    async fn run_once(&self, request: &RunRequest) -> Attempt {
        let args = build_args(request);
        let started = Instant::now();
        let mut guard = match self.spawn(&args, &request.cwd) {
            Ok(guard) => guard,
            Err(err) => return Attempt::Done(Err(err)),
        };
        let stdin = guard.child.stdin.take();
        let stdout = guard.child.stdout.take();
        let stderr = guard.child.stderr.take();

        let state = RefCell::new(StreamState::default());
        let refusal: RefCell<Option<InitCheck>> = RefCell::new(None);
        let errors = RefCell::new(String::new());

        let ended = {
            let grant = &request.grant;
            let out = async {
                tokio::join!(
                    write_stdin(stdin, request.prompt.as_bytes()),
                    read_lines(stdout, MAX_LINE_BYTES, |line| {
                        let mut state = state.borrow_mut();
                        let had_init = state.init.is_some();
                        feed_line(&mut state, line);
                        if let (false, Some(init)) = (had_init, &state.init) {
                            let check = check_init(grant, init);
                            if check == InitCheck::Fits {
                                return true;
                            }
                            *refusal.borrow_mut() = Some(check);
                            return false;
                        }
                        true
                    }),
                )
            };
            let err = async {
                *errors.borrow_mut() = read_tail(stderr, STDERR_TAIL_BYTES).await;
            };
            let waiting = async {
                tokio::pin!(out);
                tokio::pin!(err);
                let mut status: Option<Option<ExitStatus>> = None;
                let mut out_done = false;
                let mut err_done = false;
                loop {
                    tokio::select! {
                        done = guard.child.wait(), if status.is_none() => {
                            status = Some(done.ok());
                        }
                        _ = &mut out, if !out_done => out_done = true,
                        _ = &mut err, if !err_done => err_done = true,
                    }
                    if refusal.borrow().is_some() {
                        return None;
                    }
                    if status.is_some() {
                        break;
                    }
                }
                // The leader exited. Give its pipes a moment to close, then stop waiting
                // for grandchildren that hold them open.
                let drain = async {
                    if !out_done {
                        (&mut out).await;
                    }
                    if !err_done {
                        (&mut err).await;
                    }
                };
                let _ = tokio::time::timeout(DRAIN_AFTER_EXIT, drain).await;
                status
            };
            match tokio::time::timeout(request.timeout, waiting).await {
                Err(_) => Ended::TimedOut,
                Ok(None) => match refusal.borrow_mut().take() {
                    Some(InitCheck::DenyAndRetry(tools)) => Ended::Deny(tools),
                    Some(InitCheck::Refuse(why)) => Ended::Refused(why),
                    Some(InitCheck::Fits) | None => Ended::Refused(String::new()),
                },
                Ok(Some(status)) => Ended::Exited(status),
            }
        };

        match ended {
            Ended::TimedOut => {
                guard.stop().await;
                Attempt::Done(Err(timed_out(request, &state.into_inner())))
            }
            Ended::Refused(why) => {
                guard.stop().await;
                Attempt::Done(Err(HarnessError::Exit {
                    code: None,
                    tail: why,
                    cost_usd: 0.0,
                }))
            }
            Ended::Deny(tools) => {
                guard.stop().await;
                Attempt::DenyAndRetry(tools)
            }
            Ended::Exited(status) => {
                guard.sweep_leftovers();
                let code = status.and_then(|s| s.code());
                Attempt::Done(finish(
                    request,
                    state.into_inner(),
                    code,
                    &errors.into_inner(),
                    started.elapsed(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_binary_comes_from_the_env_then_the_config_then_path() {
        let config = Path::new("/Users/me/.volta/bin/claude");
        assert_eq!(
            resolve_bin(Some(OsString::from("/opt/claude")), Some(config)),
            Path::new("/opt/claude")
        );
        assert_eq!(resolve_bin(Some(OsString::new()), Some(config)), config);
        assert_eq!(resolve_bin(None, Some(config)), config);
        assert_eq!(resolve_bin(None, None), Path::new("claude"));
    }

    #[test]
    fn transcripts_live_under_the_claude_config_dir() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            projects_dir(&env(&[("HOME", "/Users/me")])),
            Some(PathBuf::from("/Users/me/.claude/projects"))
        );
        assert_eq!(
            projects_dir(&env(&[
                ("HOME", "/Users/me"),
                ("CLAUDE_CONFIG_DIR", "/cfg")
            ])),
            Some(PathBuf::from("/cfg/projects"))
        );
        assert_eq!(projects_dir(&env(&[])), None);
        assert_eq!(
            transcript_dir_name(Path::new(
                "/Users/me/Library/Application Support/Standin/state/runs/ace0-d4a6"
            )),
            "-Users-me-Library-Application-Support-Standin-state-runs-ace0-d4a6"
        );
    }
    use super::*;
    use crate::model::{ConversationKey, Effort, Lane, ModelSpec};

    #[test]
    fn scrubbed_env_drops_tokens() {
        let vars = vec![
            (OsString::from("HOME"), OsString::from("/Users/x")),
            (OsString::from("SLACK_BOT_TOKEN"), OsString::from("xoxb-1")),
            (OsString::from("GITLAB_TOKEN"), OsString::from("glpat-1")),
            (OsString::from("ANTHROPIC_API_KEY"), OsString::from("sk-1")),
        ];
        let kept = scrub_env(vars.into_iter());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "HOME");
    }

    pub(super) fn owner_request() -> RunRequest {
        RunRequest {
            run_id: uuid::Uuid::nil(),
            conversation: ConversationKey::MergeRequest {
                project: "g/r".into(),
                iid: 3,
            },
            lane: Lane::Owner,
            model: ModelSpec {
                model: "claude-opus-5-5".into(),
                effort: Effort::Medium,
            },
            prompt: "the prompt; $(touch /nope) `id`".into(),
            output_schema: serde_json::json!({"type": "object"}),
            grant: ToolGrant::Owner {
                allowed_tools: vec!["Bash".into(), "mcp__s__slack_read_thread".into()],
                disallowed_tools: vec!["mcp__s__slack_send_message".into()],
                writable_dir: PathBuf::from("/state/runs/r1"),
                deny_read: vec![
                    PathBuf::from("/state/.env"),
                    PathBuf::from("/state/runs/r0"),
                    PathBuf::from("~/.ssh"),
                ],
                shell_deny_read: vec![PathBuf::from("/state")],
                shell_allow_read: vec![
                    PathBuf::from("/state/runs/r1"),
                    PathBuf::from("/state/repos"),
                ],
                outside_reads: true,
            },
            budget_usd: 5.0,
            cwd: PathBuf::from("/state/runs/r1"),
            resume: None,
            timeout: Duration::from_secs(60),
        }
    }

    pub(super) fn research_request() -> RunRequest {
        RunRequest {
            lane: Lane::Research,
            grant: ToolGrant::Research {
                mcp_config: PathBuf::from("/state/runs/r2/mcp.json"),
            },
            budget_usd: 1.5,
            ..owner_request()
        }
    }

    fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    #[test]
    fn args_carry_model_effort_schema_budget_and_never_the_prompt() {
        let request = owner_request();
        let args = build_args(&request);
        assert_eq!(args[0], "-p");
        assert_eq!(value_of(&args, "--model"), Some("claude-opus-5-5"));
        assert_eq!(value_of(&args, "--effort"), Some("medium"));
        assert_eq!(value_of(&args, "--output-format"), Some("stream-json"));
        assert!(args.iter().any(|a| a == "--verbose"));
        let schema: serde_json::Value =
            serde_json::from_str(value_of(&args, "--json-schema").unwrap()).unwrap();
        assert_eq!(schema, request.output_schema);
        assert_eq!(value_of(&args, "--max-budget-usd"), Some("5"));
        assert!(!args.iter().any(|a| a.contains("the prompt")));
        assert!(!args.iter().any(|a| a == "--no-session-persistence"));
        assert!(!args.iter().any(|a| a == "--resume"));
    }

    #[test]
    fn owner_args_sandbox_the_shell_and_deny_write_connectors() {
        let args = build_args(&owner_request());
        let settings: serde_json::Value =
            serde_json::from_str(value_of(&args, "--settings").unwrap()).unwrap();
        assert_eq!(settings["sandbox"]["enabled"], true);
        assert_eq!(settings["sandbox"]["allowUnsandboxedCommands"], false);
        assert_eq!(value_of(&args, "--permission-mode"), Some("acceptEdits"));
        assert_eq!(
            value_of(&args, "--allowedTools"),
            Some("Bash,mcp__s__slack_read_thread")
        );
        assert_eq!(
            value_of(&args, "--disallowedTools"),
            Some("mcp__s__slack_send_message")
        );
        assert_eq!(value_of(&args, "--setting-sources"), Some("user"));
        for flag in ["--strict-mcp-config", "--mcp-config", "--tools"] {
            assert!(!args.iter().any(|a| a == flag), "{flag}");
        }
    }

    #[test]
    fn research_args_drop_owner_settings_and_grant_only_the_bridge() {
        let args = build_args(&research_request());
        assert_eq!(value_of(&args, "--setting-sources"), Some(""));
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        assert_eq!(value_of(&args, "--tools"), Some(""));
        assert_eq!(
            value_of(&args, "--mcp-config"),
            Some("/state/runs/r2/mcp.json")
        );
        let allowed = value_of(&args, "--allowedTools").unwrap();
        assert_eq!(allowed.split(',').count(), BridgeTool::ALL.len());
        assert!(allowed.split(',').all(|t| t.starts_with("mcp__standin__")));
        assert_eq!(value_of(&args, "--max-budget-usd"), Some("1.5"));
        for flag in ["--settings", "--permission-mode", "--disallowedTools"] {
            assert!(!args.iter().any(|a| a == flag), "{flag}");
        }
    }

    #[test]
    fn resume_names_the_session() {
        let request = RunRequest {
            resume: Some("sess-1".into()),
            ..research_request()
        };
        assert_eq!(value_of(&build_args(&request), "--resume"), Some("sess-1"));
    }

    #[test]
    fn owner_args_skip_empty_tool_lists() {
        let mut request = owner_request();
        request.grant = ToolGrant::Owner {
            allowed_tools: vec!["Bash".into()],
            disallowed_tools: vec![],
            writable_dir: PathBuf::from("/w"),
            deny_read: vec![],
            shell_deny_read: vec![],
            shell_allow_read: vec![],
            outside_reads: true,
        };
        let args = build_args(&request);
        assert!(!args.iter().any(|a| a == "--disallowedTools"));
    }

    #[test]
    fn budgets_are_plain_decimals() {
        assert_eq!(format_usd(2.0), "2");
        assert_eq!(format_usd(1.5), "1.5");
        assert_eq!(format_usd(0.12345), "0.1235");
        assert_eq!(format_usd(1e-9), "0");
        assert_eq!(format_usd(-1.0), "0");
        assert_eq!(format_usd(f64::NAN), "0");
        assert_eq!(format_usd(1e21), "1000000000000000000000");
    }

    fn settings_of(request: &RunRequest) -> serde_json::Value {
        serde_json::from_str(value_of(&build_args(request), "--settings").unwrap()).unwrap()
    }

    fn strings(value: &serde_json::Value) -> Vec<&str> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect()
    }

    #[test]
    fn owner_settings_confine_edits_and_deny_secret_reads() {
        let settings = settings_of(&owner_request());
        let sandbox = &settings["sandbox"];
        assert_eq!(sandbox["enabled"], true);
        assert_eq!(sandbox["autoAllowBashIfSandboxed"], true);
        assert_eq!(sandbox["allowUnsandboxedCommands"], false);
        // The shell cannot read the denied paths or the home that holds the run directory,
        // apart from the run directory and the clones.
        assert_eq!(
            strings(&sandbox["filesystem"]["denyRead"]),
            ["/state/.env", "/state/runs/r0", "~/.ssh", "/state"]
        );
        assert_eq!(
            strings(&sandbox["filesystem"]["allowRead"]),
            ["/state/runs/r1", "/state/repos"]
        );
        let permissions = &settings["permissions"];
        assert_eq!(permissions["defaultMode"], "acceptEdits");
        assert_eq!(permissions["blockWritesOutsideWorkingDirectories"], true);
        // Edits only inside the run directory; no blanket Edit or Write allow.
        assert_eq!(strings(&permissions["allow"]), ["Edit(//state/runs/r1/**)"]);
        let deny = strings(&permissions["deny"]);
        for rule in [
            "Read(//state/.env)",
            "Read(//state/.env/**)",
            "Edit(//state/.env)",
            "Read(//state/runs/r0/**)",
            "Read(~/.ssh/**)",
            "Edit(~/.ssh/**)",
        ] {
            assert!(deny.contains(&rule), "{rule} in {deny:?}");
        }
        // The run may reach the web, so the web tools are not denied.
        assert!(!deny.iter().any(|r| r.starts_with("Web")), "{deny:?}");
        let allowed = value_of(&build_args(&owner_request()), "--allowedTools")
            .unwrap()
            .to_owned();
        assert!(!allowed.split(',').any(|t| t == "Edit" || t == "Write"));
    }

    #[test]
    fn owner_settings_deny_the_web_without_outside_reads() {
        let mut request = owner_request();
        if let ToolGrant::Owner { outside_reads, .. } = &mut request.grant {
            *outside_reads = false;
        }
        let deny_rules = settings_of(&request)["permissions"]["deny"].clone();
        let deny = strings(&deny_rules);
        assert!(deny.contains(&"WebFetch"));
        assert!(deny.contains(&"WebSearch"));
    }

    fn fed(lines: &[&str]) -> StreamState {
        let mut state = StreamState::default();
        for line in lines {
            feed_line(&mut state, line);
        }
        state
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1","tools":["Bash"],"mcp_servers":[],"model":"m"}"#;
    const TOOL_USE: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}},{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"/x"}}]}}"#;
    const TOOL_RESULT: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"no such file"}]}}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":3,"result":"done","session_id":"s1","total_cost_usd":0.25,"structured_output":{"summary":"ok","proposals":[]}}"#;

    #[test]
    fn stream_lines_build_the_state() {
        let state = fed(&[INIT, "not json", "", TOOL_USE, TOOL_RESULT, RESULT]);
        assert_eq!(state.init.as_ref().unwrap().tools, ["Bash"]);
        assert_eq!(state.session_id.as_deref(), Some("s1"));
        assert_eq!(state.tool_calls.len(), 2);
        assert_eq!(state.tool_calls[0].name, "Bash");
        assert_eq!(state.tool_calls[0].input["command"], "ls");
        assert!(!state.tool_calls[0].is_error);
        assert!(state.tool_calls[1].is_error);
        assert_eq!(state.result.as_ref().unwrap()["num_turns"], 3);
    }

    #[test]
    fn a_good_result_finishes() {
        let state = fed(&[INIT, TOOL_USE, RESULT]);
        let done = finish(&owner_request(), state, Some(0), "", Duration::from_secs(2)).unwrap();
        assert_eq!(done.session_id, "s1");
        assert_eq!(done.cost_usd, 0.25);
        assert_eq!(done.num_turns, 3);
        assert_eq!(done.output["summary"], "ok");
        assert_eq!(done.tool_calls.len(), 2);
        assert_eq!(done.duration, Duration::from_secs(2));
    }

    #[test]
    fn is_error_fails_and_keeps_the_cost() {
        let line = r#"{"type":"result","is_error":true,"result":"api down","total_cost_usd":0.5,"session_id":"s1"}"#;
        let err = finish(&owner_request(), fed(&[line]), Some(0), "", Duration::ZERO).unwrap_err();
        match err {
            HarnessError::Exit { tail, cost_usd, .. } => {
                assert_eq!(tail, "api down");
                assert_eq!(cost_usd, 0.5);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn budget_stops_map_to_budget_errors() {
        for line in [
            r#"{"type":"result","subtype":"error_max_budget_usd","is_error":true,"total_cost_usd":5.1}"#,
            r#"{"type":"result","is_error":true,"terminal_reason":"max_budget","total_cost_usd":5.1}"#,
        ] {
            let err =
                finish(&owner_request(), fed(&[line]), Some(1), "", Duration::ZERO).unwrap_err();
            assert!(
                matches!(err, HarnessError::Budget { budget_usd, cost_usd } if budget_usd == 5.0 && cost_usd == 5.1),
                "{err:?}"
            );
        }
    }

    #[test]
    fn non_zero_exit_reports_stderr() {
        let err = finish(
            &owner_request(),
            StreamState::default(),
            Some(3),
            "not logged in\n",
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(
            matches!(&err, HarnessError::Exit { code: Some(3), tail, cost_usd } if tail == "not logged in" && *cost_usd == 0.0),
            "{err:?}"
        );
    }

    #[test]
    fn unknown_session_on_resume_is_session_gone() {
        let request = RunRequest {
            resume: Some("old".into()),
            ..owner_request()
        };
        let err = finish(
            &request,
            StreamState::default(),
            Some(1),
            "No conversation found with session ID: old",
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(matches!(err, HarnessError::SessionGone(id) if id == "old"));
        // The same text without a resume is a plain failure.
        let err = finish(
            &owner_request(),
            StreamState::default(),
            Some(1),
            "No conversation found with session ID: old",
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(matches!(err, HarnessError::Exit { .. }));
    }

    #[test]
    fn missing_or_bad_output_is_an_output_error() {
        let cases = [
            vec![],
            vec![r#"{"type":"result","is_error":false,"result":"plain text","session_id":"s"}"#],
            vec![r#"{"type":"result","is_error":false,"structured_output":null,"session_id":"s"}"#],
            vec![r#"{"type":"result","is_error":false,"structured_output":[1],"session_id":"s"}"#],
            vec![r#"{"type":"result","is_error":false,"structured_output":{}}"#],
        ];
        for lines in cases {
            let err =
                finish(&owner_request(), fed(&lines), Some(0), "", Duration::ZERO).unwrap_err();
            assert!(
                matches!(err, HarnessError::Output { .. }),
                "{lines:?}: {err:?}"
            );
        }
    }

    #[test]
    fn session_id_falls_back_to_earlier_lines() {
        let line = r#"{"type":"result","is_error":false,"structured_output":{"a":1}}"#;
        let done = finish(
            &owner_request(),
            fed(&[INIT, line]),
            Some(0),
            "",
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(done.session_id, "s1");
    }

    #[test]
    fn long_errors_keep_their_end() {
        let text = format!("{}END", "x".repeat(2000));
        assert_eq!(tail(&text).chars().count(), TAIL_CHARS);
        assert!(tail(&text).ends_with("END"));
    }

    fn init(tools: &[&str], servers: &[(&str, &str)]) -> HarnessInit {
        HarnessInit {
            tools: tools.iter().map(|t| (*t).to_owned()).collect(),
            mcp_servers: servers
                .iter()
                .map(|(n, s)| ((*n).to_owned(), (*s).to_owned()))
                .collect(),
            model: String::new(),
        }
    }

    #[test]
    fn owner_init_must_not_bring_new_write_connectors() {
        let grant = owner_request().grant;
        let ok = init(
            &[
                "Bash",
                "mcp__s__slack_read_thread",
                "mcp__s__slack_send_message",
                "mcp__new__read_page",
            ],
            &[],
        );
        assert_eq!(check_init(&grant, &ok), InitCheck::Fits);
        let bad = init(&["Bash", "mcp__new__post_message"], &[]);
        assert_eq!(
            check_init(&grant, &bad),
            InitCheck::DenyAndRetry(vec!["mcp__new__post_message".into()])
        );
    }

    #[test]
    fn owner_init_without_outside_reads_must_not_bring_any_connector() {
        let mut grant = owner_request().grant;
        if let ToolGrant::Owner {
            outside_reads,
            disallowed_tools,
            ..
        } = &mut grant
        {
            *outside_reads = false;
            disallowed_tools.push("mcp__s__slack_read_thread".into());
        }
        let tools = init(
            &[
                "Bash",
                "mcp__s__slack_read_thread",
                "mcp__s__slack_send_message",
                "mcp__new__read_page",
            ],
            &[],
        );
        assert_eq!(
            check_init(&grant, &tools),
            InitCheck::DenyAndRetry(vec!["mcp__new__read_page".into()])
        );
    }

    fn refusal(check: InitCheck) -> String {
        match check {
            InitCheck::Refuse(why) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn research_init_must_be_bridge_only_and_connected() {
        let grant = research_request().grant;
        let names = bridge_tool_names();
        let mut tools: Vec<&str> = names.iter().map(String::as_str).collect();
        tools.extend(RESEARCH_EXTRA_TOOLS);
        assert_eq!(
            check_init(&grant, &init(&tools, &[("standin", "connected")])),
            InitCheck::Fits
        );
        assert!(
            refusal(check_init(&grant, &init(&tools, &[("standin", "failed")]))).contains("failed")
        );
        assert!(refusal(check_init(&grant, &init(&tools, &[]))).contains("missing"));
        tools.push("Bash");
        assert!(
            refusal(check_init(
                &grant,
                &init(&tools, &[("standin", "connected")])
            ))
            .contains("Bash")
        );
    }
}

/// Runs against a fake `claude`: a shell script in a temp dir, as v1's `test/agent.test.ts` did
/// with node scripts. No test starts the real CLI.
#[cfg(test)]
mod process_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use super::tests::{owner_request, research_request};
    use super::*;

    const INIT_LINE: &str = r#"{"type":"system","subtype":"init","session_id":"s1","tools":["Bash","Read"],"mcp_servers":[],"model":"m"}"#;
    const RESULT_LINE: &str = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":2,"result":"done","session_id":"s1","total_cost_usd":0.25,"structured_output":{"summary":"ok","proposals":[]}}"#;

    struct Fake {
        dir: tempfile::TempDir,
        harness: ClaudeHarness,
    }

    impl Fake {
        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.path(name)).unwrap_or_default()
        }
    }

    /// Writes an executable stand-in for the claude CLI. `$D` in the body is the temp dir.
    fn fake(body: &str) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        let script = format!("#!/bin/sh\nD='{}'\n{body}\n", dir.path().to_string_lossy());
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = vec![
            (OsString::from("PATH"), OsString::from("/bin:/usr/bin")),
            (OsString::from("HOME"), dir.path().as_os_str().to_owned()),
        ];
        let mut harness = ClaudeHarness::new(bin, env);
        harness.kill_grace = Duration::from_millis(300);
        Fake { dir, harness }
    }

    fn request_in(fake: &Fake, base: RunRequest) -> RunRequest {
        RunRequest {
            cwd: fake.dir.path().to_path_buf(),
            ..base
        }
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Waits up to two seconds for a process to be gone.
    async fn gone(pid: &str) -> bool {
        for _ in 0..40 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    async fn wait_for_file(path: &Path) {
        for _ in 0..200 {
            if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} never appeared", path.display());
    }

    #[tokio::test]
    async fn a_run_sends_the_prompt_on_stdin_and_returns_the_result() {
        let fake = fake(&format!(
            r#"printf '%s\0' "$@" > "$D/args"
cat > "$D/stdin"
pwd > "$D/cwd"
env > "$D/env"
echo '{INIT_LINE}'
echo 'not json'
echo '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"ls"}}}}]}}}}'
echo '{RESULT_LINE}'"#
        ));
        let request = request_in(&fake, owner_request());
        let done = fake.harness.run(request.clone()).await.unwrap();

        assert_eq!(done.session_id, "s1");
        assert_eq!(done.cost_usd, 0.25);
        assert_eq!(done.num_turns, 2);
        assert_eq!(done.output["summary"], "ok");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Bash");

        let args: Vec<String> = fake
            .read("args")
            .split('\0')
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .collect();
        let expected: Vec<String> = build_args(&request)
            .into_iter()
            .filter(|a| !a.is_empty())
            .collect();
        assert_eq!(args, expected);
        assert_eq!(fake.read("stdin"), request.prompt);
        let cwd = std::fs::canonicalize(fake.read("cwd").trim()).unwrap();
        assert_eq!(cwd, std::fs::canonicalize(fake.dir.path()).unwrap());
        // Only the scrubbed environment reaches the child, not the test's own variables.
        let env = fake.read("env");
        assert!(env.contains("PATH=/bin:/usr/bin"));
        assert!(!env.contains("CARGO"), "{env}");
    }

    #[tokio::test]
    async fn research_args_reach_the_child_with_empty_values_intact() {
        let fake = fake(&format!(
            r#"printf '[%s]\n' "$@" > "$D/args"
cat > /dev/null
echo '{RESULT_LINE}'"#
        ));
        let request = request_in(&fake, research_request());
        fake.harness.run(request).await.unwrap();
        let args = fake.read("args");
        assert!(args.contains("[--setting-sources]\n[]\n[--strict-mcp-config]"));
        assert!(args.contains("[--tools]\n[]\n[--mcp-config]"));
    }

    #[tokio::test]
    async fn is_error_fails_and_reports_the_cost() {
        let fake = fake(
            r#"echo '{"type":"result","is_error":true,"result":"api down","total_cost_usd":0.5,"session_id":"s"}'"#,
        );
        let err = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HarnessError::Exit { tail, cost_usd, .. } if tail == "api down" && *cost_usd == 0.5),
            "{err:?}"
        );
        assert_eq!(err.cost_usd(), 0.5);
    }

    #[tokio::test]
    async fn a_failed_exit_reports_stderr() {
        let fake = fake("echo 'not logged in' >&2\nexit 3");
        let err = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HarnessError::Exit { code: Some(3), tail, .. } if tail == "not logged in"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_lost_session_is_session_gone() {
        let fake = fake("echo 'No conversation found with session ID: old' >&2\nexit 1");
        let request = RunRequest {
            resume: Some("old".into()),
            ..request_in(&fake, owner_request())
        };
        let err = fake.harness.run(request).await.unwrap_err();
        assert!(matches!(err, HarnessError::SessionGone(id) if id == "old"));
    }

    #[tokio::test]
    async fn plain_text_output_is_an_output_error() {
        let fake = fake("echo 'Welcome to claude {'");
        let err = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap_err();
        // No result line, so the cost is unknown and the whole budget counts.
        let budget = owner_request().budget_usd;
        assert!(
            matches!(&err, HarnessError::Output { cost_usd, .. } if *cost_usd == budget),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_missing_binary_is_a_spawn_error() {
        let mut fake = fake("");
        fake.harness.bin = fake.path("does-not-exist");
        let err = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap_err();
        assert!(matches!(err, HarnessError::Spawn(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let fake = fake(
            r#"sleep 60 &
echo $! > "$D/grandchild"
echo $$ > "$D/pid"
sleep 60"#,
        );
        let request = RunRequest {
            timeout: Duration::from_millis(800),
            ..request_in(&fake, owner_request())
        };
        let budget = request.budget_usd;
        let started = Instant::now();
        let err = fake.harness.run(request).await.unwrap_err();
        // No result line came, so the whole budget counts toward the day.
        assert!(
            matches!(&err, HarnessError::Timeout { cost_usd, .. } if *cost_usd == budget),
            "{err:?}"
        );
        assert!(budget > 0.0);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(gone(&fake.read("pid")).await, "the child must be gone");
        assert!(
            gone(&fake.read("grandchild")).await,
            "the grandchild must be gone"
        );
    }

    #[tokio::test]
    async fn a_term_ignoring_child_is_killed_after_the_grace() {
        let fake = fake(
            r#"trap '' TERM
echo $$ > "$D/pid"
while :; do sleep 1; done"#,
        );
        let request = RunRequest {
            timeout: Duration::from_millis(500),
            ..request_in(&fake, owner_request())
        };
        let err = fake.harness.run(request).await.unwrap_err();
        assert!(matches!(err, HarnessError::Timeout { .. }));
        assert!(gone(&fake.read("pid")).await);
    }

    #[tokio::test]
    async fn dropping_the_run_stops_the_child() {
        let fake = fake(
            r#"sleep 60 &
echo $! > "$D/grandchild"
echo $$ > "$D/pid"
sleep 60"#,
        );
        let request = request_in(&fake, owner_request());
        let pid_file = fake.path("pid");
        tokio::select! {
            _ = fake.harness.run(request) => panic!("the run must not finish"),
            _ = wait_for_file(&pid_file) => {}
        }
        // The run future is dropped here, as the daemon does on shutdown.
        assert!(gone(&fake.read("pid")).await, "the child must be gone");
        assert!(gone(&fake.read("grandchild")).await);
    }

    #[tokio::test]
    async fn a_grandchild_holding_stdout_does_not_hold_the_run() {
        let fake = fake(&format!(
            r#"sleep 30 &
echo $! > "$D/grandchild"
echo '{RESULT_LINE}'"#
        ));
        let started = Instant::now();
        let done = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap();
        assert_eq!(done.session_id, "s1");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(gone(&fake.read("grandchild")).await, "leftovers are swept");
    }

    #[tokio::test]
    async fn a_research_run_with_extra_tools_is_stopped_at_init() {
        let fake = fake(
            r#"echo $$ > "$D/pid"
echo '{"type":"system","subtype":"init","session_id":"s1","tools":["Bash","mcp__standin__slack_search"],"mcp_servers":[{"name":"standin","status":"connected"}]}'
sleep 60"#,
        );
        let started = Instant::now();
        let err = fake
            .harness
            .run(request_in(&fake, research_request()))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            matches!(&err, HarnessError::Exit { code: None, tail, .. } if tail.contains("Bash")),
            "{err:?}"
        );
        assert!(gone(&fake.read("pid")).await);
    }

    #[tokio::test]
    async fn a_connector_that_connected_after_the_probe_is_denied_and_the_run_goes_on() {
        let fake = fake(&format!(
            r#"echo start >> "$D/starts"
printf '%s\n' "$@" > "$D/args"
case "$*" in
  *mcp__late__post_message*)
    echo '{INIT_LINE}'
    echo '{RESULT_LINE}' ;;
  *)
    echo '{{"type":"system","subtype":"init","session_id":"s0","tools":["Bash","mcp__late__post_message"],"mcp_servers":[{{"name":"late","status":"connected"}}]}}'
    sleep 60 ;;
esac"#
        ));
        let started = Instant::now();
        let done = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(done.output["summary"], "ok");
        assert_eq!(fake.read("starts").lines().count(), 2);
        let args = fake.read("args");
        assert!(
            args.contains("mcp__s__slack_send_message,mcp__late__post_message\n"),
            "{args}"
        );

        // A later run denies the tool from the start and needs no second start.
        fake.harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap();
        assert_eq!(fake.read("starts").lines().count(), 3);
    }

    #[tokio::test]
    async fn another_new_connector_on_the_retry_fails_the_run() {
        let fake = fake(
            r#"echo start >> "$D/starts"
n=$(wc -l < "$D/starts" | tr -d ' ')
echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s0\",\"tools\":[\"mcp__late${n}__post_message\"],\"mcp_servers\":[]}"
sleep 60"#,
        );
        let err = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HarnessError::Exit { code: None, tail, .. } if tail.contains("mcp__late2__post_message")),
            "{err:?}"
        );
        assert_eq!(fake.read("starts").lines().count(), 2);
    }

    #[test]
    fn learned_connector_reads_are_denied_only_without_outside_reads() {
        let harness = ClaudeHarness::new(PathBuf::from("claude"), vec![]);
        harness.learn_connectors(&[
            "mcp__late__read_page".into(),
            "mcp__late__post_message".into(),
        ]);
        let denied = |outside: bool| {
            let mut grant = owner_request().grant;
            if let ToolGrant::Owner { outside_reads, .. } = &mut grant {
                *outside_reads = outside;
            }
            harness.deny_learned(&mut grant);
            match grant {
                ToolGrant::Owner {
                    disallowed_tools, ..
                } => disallowed_tools,
                ToolGrant::Research { .. } => unreachable!(),
            }
        };
        assert_eq!(
            denied(true),
            ["mcp__s__slack_send_message", "mcp__late__post_message"]
        );
        assert_eq!(
            denied(false),
            [
                "mcp__s__slack_send_message",
                "mcp__late__read_page",
                "mcp__late__post_message"
            ]
        );
    }

    #[tokio::test]
    async fn a_research_run_with_a_dead_bridge_is_stopped_at_init() {
        let fake = fake(
            r#"echo '{"type":"system","subtype":"init","session_id":"s1","tools":[],"mcp_servers":[{"name":"standin","status":"failed"}]}'
sleep 60"#,
        );
        let err = fake
            .harness
            .run(request_in(&fake, research_request()))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HarnessError::Exit { tail, .. } if tail.contains("not connected")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn probe_returns_the_init_line_and_stops_the_cli() {
        let fake = fake(&format!(
            r#"printf '%s\n' "$@" > "$D/args"
echo $$ > "$D/pid"
echo '{INIT_LINE}'
sleep 60"#
        ));
        let started = Instant::now();
        let init = fake.harness.probe(fake.dir.path()).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(init.tools, ["Bash", "Read"]);
        assert!(gone(&fake.read("pid")).await);
        let args = fake.read("args");
        assert!(args.contains("stream-json"));
        assert!(args.contains("--no-session-persistence"));
        assert!(args.contains("--setting-sources\nuser\n"));
    }

    #[tokio::test]
    async fn probe_reports_a_cli_that_prints_no_init() {
        let fake = fake("echo 'please log in' >&2\nexit 1");
        let err = fake.harness.probe(fake.dir.path()).await.unwrap_err();
        assert!(
            matches!(&err, HarnessError::Spawn(text) if text.contains("please log in")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn read_lines_drops_long_lines_and_keeps_reading() {
        let input = b"one\ntwo-is-too-long\nthree\nfour\n".as_slice();
        let mut seen = Vec::new();
        read_lines(Some(input), 8, |line| {
            seen.push(line.to_owned());
            true
        })
        .await;
        // "two-is-too-long" is over the cap and dropped; the lines after it are still read.
        assert_eq!(seen, ["one", "three", "four"]);

        let mut seen = Vec::new();
        read_lines(Some(b"a\nb\nc".as_slice()), 1024, |line| {
            seen.push(line.to_owned());
            line != "b"
        })
        .await;
        assert_eq!(seen, ["a", "b"]);
    }

    #[test]
    fn the_result_line_is_taken_after_the_output_cap() {
        let mut state = StreamState::default();
        feed_line(&mut state, INIT_LINE);
        // A long run: tool output well past the cap in total.
        let tool = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Read","input":{{"pad":"{}"}}}}]}}}}"#,
            "x".repeat(1024 * 1024)
        );
        for _ in 0..(MAX_OUTPUT_BYTES / (1024 * 1024) + 2) {
            feed_line(&mut state, &tool);
        }
        let kept = state.tool_calls.len();
        assert!(kept <= MAX_OUTPUT_BYTES / (1024 * 1024), "{kept}");
        feed_line(&mut state, RESULT_LINE);
        let done = finish(&owner_request(), state, Some(0), "", Duration::ZERO).unwrap();
        assert_eq!(done.cost_usd, 0.25);
        assert_eq!(done.session_id, "s1");
    }

    #[tokio::test]
    async fn a_long_run_still_returns_its_result() {
        // About 24 MB of tool output before the result line, more than MAX_OUTPUT_BYTES.
        let fake = fake(&format!(
            r#"echo '{INIT_LINE}'
pad=$(head -c 1048576 /dev/zero | tr '\0' 'x')
i=0
while [ $i -lt 24 ]; do
  printf '{{"type":"user","message":{{"content":[{{"type":"tool_result","content":"%s"}}]}}}}\n' "$pad"
  i=$((i+1))
done
echo '{RESULT_LINE}'"#
        ));
        let done = fake
            .harness
            .run(request_in(&fake, owner_request()))
            .await
            .unwrap();
        assert_eq!(done.cost_usd, 0.25);
        assert_eq!(done.session_id, "s1");
    }

    #[tokio::test]
    async fn read_tail_keeps_the_end() {
        let input = vec![b'x'; 100_000];
        let mut with_end = input.clone();
        with_end.extend_from_slice(b"END");
        let tail = read_tail(Some(with_end.as_slice()), 10).await;
        assert_eq!(tail, "xxxxxxxEND");
    }
}
