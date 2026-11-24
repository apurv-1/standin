//! Harnesses: how model work runs.
//!
//! Owner: the harness and bridge engineer (owns `harness/` and `bridge/`).
//! `claude::ClaudeHarness` implements `traits::Harness`. This file builds the per-lane setup that
//! handlers turn into a `RunRequest`.
//!
//! The two lanes, from docs/design.md:
//! - Owner lane: the owner's setup loads (connectors, CLAUDE.md, skills). Built-in tools, a shell
//!   sandboxed to the working directory, file edits, subagents, and connector tools whose names
//!   read as reads. Every other connector tool is denied. Cwd is a fresh worktree or an empty run
//!   directory.
//! - Research lane: `--setting-sources "" --strict-mcp-config --tools ""`, and the only tools come
//!   from `standin mcp-read` passed with `--mcp-config`.
//!
//! No run both reads other people's text and holds a tool that writes as the owner. The owner lane
//! never holds a write connector, and the research lane holds nothing but reads.

#![allow(unused_variables)] // Stubs: remove once implemented.

pub mod claude;
pub mod tools;

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::model::{Lane, ModelSpec, ToolGrant};
use tools::ConnectorAllowlist;

/// Built-in Claude Code tools the owner lane may use. Bash runs inside the sandbox.
pub const OWNER_BUILTIN_TOOLS: &[&str] = &[
    "Bash",
    "Read",
    "Grep",
    "Glob",
    "Edit",
    "Write",
    "Task",
    "TodoWrite",
    "WebSearch",
    "WebFetch",
];

/// Everything lane-specific about a run, before the prompt is known.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneSetup {
    pub lane: Lane,
    pub model: ModelSpec,
    pub budget_usd: f64,
    pub grant: ToolGrant,
    pub cwd: PathBuf,
}

/// Builds the owner lane setup for a run in `cwd` (a worktree or an empty run directory).
pub fn owner_lane(config: &Config, allowlist: &ConnectorAllowlist, cwd: &Path) -> LaneSetup {
    todo!()
}

/// Builds the research lane setup. `mcp_config` is the file written by
/// `bridge::write_mcp_config` for this run; `cwd` is an empty run directory.
pub fn research_lane(config: &Config, mcp_config: &Path, cwd: &Path) -> LaneSetup {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_tools_include_the_sandboxed_shell() {
        assert!(OWNER_BUILTIN_TOOLS.contains(&"Bash"));
        assert!(OWNER_BUILTIN_TOOLS.contains(&"Task"));
    }
}
