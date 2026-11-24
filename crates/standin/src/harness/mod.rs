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
/// The allowed tools are the built-in owner tools plus the read-only connector tools; every other
/// connector tool from the probe is denied by name.
pub fn owner_lane(config: &Config, allowlist: &ConnectorAllowlist, cwd: &Path) -> LaneSetup {
    let mut allowed_tools: Vec<String> = OWNER_BUILTIN_TOOLS
        .iter()
        .map(|t| (*t).to_owned())
        .collect();
    for tool in &allowlist.allowed {
        // A name on both lists is denied: deny always wins.
        if !allowed_tools.contains(tool) && !allowlist.denied.contains(tool) {
            allowed_tools.push(tool.clone());
        }
    }
    LaneSetup {
        lane: Lane::Owner,
        model: config.models.owner.clone(),
        budget_usd: config.limits.owner_run_usd,
        grant: ToolGrant::Owner {
            allowed_tools,
            disallowed_tools: allowlist.denied.clone(),
            writable_dir: cwd.to_path_buf(),
        },
        cwd: cwd.to_path_buf(),
    }
}

/// Builds the research lane setup. `mcp_config` is the file written by
/// `bridge::write_mcp_config` for this run; `cwd` is an empty run directory.
pub fn research_lane(config: &Config, mcp_config: &Path, cwd: &Path) -> LaneSetup {
    LaneSetup {
        lane: Lane::Research,
        model: config.models.research.clone(),
        budget_usd: config.limits.research_run_usd,
        grant: ToolGrant::Research {
            mcp_config: mcp_config.to_path_buf(),
        },
        cwd: cwd.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::model::Effort;

    fn config() -> Config {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "owner": { "slack_user_id": "U1", "slack_team_id": "T1" }
        }))
        .unwrap();
        config.models.research.effort = Effort::Low;
        config.limits.owner_run_usd = 4.0;
        config.limits.research_run_usd = 1.5;
        config
    }

    #[test]
    fn owner_tools_include_the_sandboxed_shell() {
        assert!(OWNER_BUILTIN_TOOLS.contains(&"Bash"));
        assert!(OWNER_BUILTIN_TOOLS.contains(&"Task"));
    }

    #[test]
    fn owner_lane_allows_builtins_and_connector_reads_only() {
        let allowlist = ConnectorAllowlist {
            allowed: vec![
                "mcp__slack__slack_read_thread".into(),
                "mcp__x__both".into(),
            ],
            denied: vec![
                "mcp__slack__slack_send_message".into(),
                "mcp__x__both".into(),
            ],
        };
        let setup = owner_lane(&config(), &allowlist, Path::new("/state/runs/r1"));
        assert_eq!(setup.lane, Lane::Owner);
        assert_eq!(setup.model.model, "claude-opus-5-5");
        assert_eq!(setup.model.effort, Effort::Medium);
        assert_eq!(setup.budget_usd, 4.0);
        assert_eq!(setup.cwd, Path::new("/state/runs/r1"));
        let ToolGrant::Owner {
            allowed_tools,
            disallowed_tools,
            writable_dir,
        } = setup.grant
        else {
            panic!("owner grant expected");
        };
        assert!(allowed_tools.iter().any(|t| t == "Bash"));
        assert!(
            allowed_tools
                .iter()
                .any(|t| t == "mcp__slack__slack_read_thread")
        );
        assert!(!allowed_tools.iter().any(|t| t == "mcp__x__both"));
        assert!(
            !allowed_tools
                .iter()
                .any(|t| t == "mcp__slack__slack_send_message")
        );
        assert_eq!(
            disallowed_tools,
            ["mcp__slack__slack_send_message", "mcp__x__both"]
        );
        assert_eq!(writable_dir, Path::new("/state/runs/r1"));
    }

    #[test]
    fn research_lane_uses_only_the_bridge() {
        let setup = research_lane(
            &config(),
            Path::new("/state/runs/r2/mcp.json"),
            Path::new("/state/runs/r2"),
        );
        assert_eq!(setup.lane, Lane::Research);
        assert_eq!(setup.model.effort, Effort::Low);
        assert_eq!(setup.budget_usd, 1.5);
        assert_eq!(
            setup.grant,
            ToolGrant::Research {
                mcp_config: PathBuf::from("/state/runs/r2/mcp.json")
            }
        );
    }
}
