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
//!   cwd, `--allowedTools` and `--disallowedTools` from the grant, and
//!   `--permission-mode acceptEdits`.
//! - Research lane adds `--setting-sources "" --strict-mcp-config --tools ""
//!   --mcp-config <file> --allowedTools mcp__standin__*`.
//! - The prompt goes in on stdin, never in argv.
//! - The environment is scrubbed: only `ENV_ALLOWLIST` variables pass, so no Slack or GitLab token
//!   reaches a child. `STANDIN_CLAUDE_BIN` overrides the binary for tests and development.
//! - Output is read line by line: the init line, assistant tool uses (recorded as
//!   `ToolCallRecord`s), and the final `result` line with `session_id`, `total_cost_usd`,
//!   `num_turns`, `is_error` and `structured_output`. stdout and stderr are capped at
//!   `MAX_OUTPUT_BYTES`.
//! - Timeout or drop of the future: SIGTERM, then SIGKILL after `KILL_GRACE`. The child is spawned
//!   with `kill_on_drop`.
//! - Failures map to `HarnessError`; a failed run still reports the cost it used.
//! - A resume of an unknown session maps to `HarnessError::SessionGone`, so the caller starts a
//!   fresh session with a new context pack.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{HarnessKind, RunRequest, RunResult, ToolCallRecord};
use crate::traits::{Harness, HarnessError, HarnessInit, LocalFuture};

/// Overrides the `claude` binary.
pub const BIN_ENV: &str = "STANDIN_CLAUDE_BIN";
/// A stuck child gets this long after SIGTERM before SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(5);
/// Caps captured output, so a runaway child cannot fill memory.
pub const MAX_OUTPUT_BYTES: usize = 20 * 1024 * 1024;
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
#[derive(Debug, Clone)]
pub struct ClaudeHarness {
    /// The `claude` binary.
    pub bin: PathBuf,
    /// The scrubbed environment every child gets.
    pub env: Vec<(OsString, OsString)>,
}

impl ClaudeHarness {
    /// Finds the binary (`STANDIN_CLAUDE_BIN` or `claude` on `PATH`) and scrubs the current
    /// environment.
    pub fn from_env() -> ClaudeHarness {
        todo!()
    }
}

/// Keeps only `ENV_ALLOWLIST` variables.
pub fn scrub_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    vars.filter(|(key, _)| key.to_str().is_some_and(|key| ENV_ALLOWLIST.contains(&key)))
        .collect()
}

/// The full argument list for a run. The prompt is not in it.
pub fn build_args(request: &RunRequest) -> Vec<String> {
    todo!()
}

/// The `--settings` JSON for the owner lane: sandbox on, writes only inside `writable_dir`.
pub fn sandbox_settings(writable_dir: &Path) -> serde_json::Value {
    todo!()
}

/// What the stream told us so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamState {
    pub init: Option<HarnessInit>,
    pub tool_calls: Vec<ToolCallRecord>,
    /// The parsed final `result` line.
    pub result: Option<serde_json::Value>,
}

/// Feeds one stdout line into the state. Lines that are not JSON are ignored.
pub fn feed_line(state: &mut StreamState, line: &str) {
    todo!()
}

/// Turns the final state and exit code into the run's result or error.
pub fn finish(
    request: &RunRequest,
    state: StreamState,
    exit_code: Option<i32>,
    stderr_tail: &str,
    elapsed: Duration,
) -> Result<RunResult, HarnessError> {
    todo!()
}

impl Harness for ClaudeHarness {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn probe(&self, cwd: &Path) -> LocalFuture<'_, Result<HarnessInit, HarnessError>> {
        todo!()
    }

    fn run(&self, request: RunRequest) -> LocalFuture<'_, Result<RunResult, HarnessError>> {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubbed_env_drops_tokens() {
        let vars = vec![
            (OsString::from("HOME"), OsString::from("/Users/x")),
            (OsString::from("SLACK_BOT_TOKEN"), OsString::from("xoxb-1")),
            (OsString::from("GITLAB_TOKEN"), OsString::from("glpat-1")),
        ];
        let kept = scrub_env(vars.into_iter());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "HOME");
    }
}
