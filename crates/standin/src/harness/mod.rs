//! Harnesses: how model work runs.
//!
//! Owner: the harness and bridge engineer (owns `harness/` and `bridge/`).
//! `claude::ClaudeHarness` implements `traits::Harness`. This file builds the per-lane setup that
//! handlers turn into a `RunRequest`.
//!
//! The two lanes, from docs/design.md:
//! - Owner lane: the owner's setup loads (connectors, CLAUDE.md, skills). Built-in tools, a shell
//!   sandboxed to the working directory, file edits confined to it, and subagents. Cwd is a fresh
//!   worktree or an empty run directory. The run cannot read standin's home (config, `.env`, the
//!   state database, logs, other runs' directories) or the usual credential folders, with the
//!   shell or the file tools. Web tools and connector tools whose names read as reads are granted
//!   only when every event and context piece of the work is the owner's own text; every other
//!   connector tool is always denied.
//! - Research lane: `--setting-sources "" --strict-mcp-config --tools ""`, and the only tools come
//!   from `standin mcp-read` passed with `--mcp-config`.
//!
//! No run both reads other people's text and holds a tool that writes as the owner. The owner lane
//! never holds a write connector, and the research lane holds nothing but reads.

pub mod claude;
pub mod tools;

use std::path::{Path, PathBuf};

use crate::config::{Config, Paths};
use crate::model::{Lane, ModelSpec, ToolGrant};
use tools::ConnectorAllowlist;

/// Built-in Claude Code tools the owner lane may use. Bash runs inside the sandbox. `Read`, `Grep`
/// and `Glob` are allowed anywhere except the `deny_read` paths. `Edit` and `Write` are not listed:
/// a bare name would allow them at any path, so the settings allow `Edit` only inside the working
/// directory instead.
pub const OWNER_BUILTIN_TOOLS: &[&str] = &["Bash", "Read", "Grep", "Glob", "Task", "TodoWrite"];

/// Built-in tools that reach the web. Granted only to work the owner alone wrote, because a page
/// fetch is also a way to send data out.
pub const WEB_TOOLS: &[&str] = &["WebSearch", "WebFetch"];

/// Credential folders and files no owner lane run may read. `~/` is expanded by the CLI.
pub const CREDENTIAL_PATHS: &[&str] = &[
    "~/.ssh",
    "~/.aws",
    "~/.config/gh",
    "~/.config/glab-cli",
    "~/Library/Application Support/glab-cli",
    "~/.netrc",
    "~/.gnupg",
    "~/Library/Keychains",
];

/// Who wrote what an owner lane run reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerContent {
    /// Every event and context piece is the owner's own text, and no repository is checked out.
    OwnerOnly,
    /// Something else is in the run: a promoted conversation, a linked thread or MR, standin's
    /// own earlier lines, or repository files.
    Mixed,
}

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
///
/// Every connector tool from the probe that is not a read is denied by name. Read-only connector
/// tools and the web tools are allowed for `OwnerContent::OwnerOnly` work, and denied by name
/// otherwise, so an allow rule in the owner's own settings cannot bring them back.
pub fn owner_lane(
    config: &Config,
    paths: &Paths,
    allowlist: &ConnectorAllowlist,
    cwd: &Path,
    content: OwnerContent,
) -> LaneSetup {
    let outside_reads = content == OwnerContent::OwnerOnly;
    let mut allowed_tools: Vec<String> = OWNER_BUILTIN_TOOLS
        .iter()
        .map(|t| (*t).to_owned())
        .collect();
    let mut disallowed_tools = allowlist.denied.clone();
    let outside = WEB_TOOLS
        .iter()
        .map(|t| (*t).to_owned())
        .chain(allowlist.allowed.iter().cloned());
    for tool in outside {
        if outside_reads {
            // A name on both lists is denied: deny always wins.
            if !allowed_tools.contains(&tool) && !disallowed_tools.contains(&tool) {
                allowed_tools.push(tool);
            }
        } else if !disallowed_tools.contains(&tool) {
            disallowed_tools.push(tool);
        }
    }
    let shell_allow_read = vec![cwd.to_path_buf(), paths.repos_dir.clone()];
    LaneSetup {
        lane: Lane::Owner,
        model: config.models.owner.clone(),
        budget_usd: config.limits.owner_run_usd,
        grant: ToolGrant::Owner {
            allowed_tools,
            disallowed_tools,
            writable_dir: cwd.to_path_buf(),
            deny_read: owner_deny_read(paths, &shell_allow_read),
            shell_deny_read: vec![paths.home.clone()],
            shell_allow_read,
            outside_reads,
        },
        cwd: cwd.to_path_buf(),
    }
}

/// What an owner lane run must not read: the credential folders, standin's own files, and every
/// entry of standin's home that neither is nor holds one of `keep`.
///
/// The run's working directory sits inside the home, and a deny rule cannot be lifted by an allow
/// rule, so the home itself cannot be denied to the file tools. Instead the walk goes down from
/// the home towards each kept path and denies every other entry it passes, such as other runs'
/// directories and worktrees. Entries made after the run started are not on this list; the
/// sandbox still keeps the shell out of them, because it denies the whole home.
pub fn owner_deny_read(paths: &Paths, keep: &[PathBuf]) -> Vec<PathBuf> {
    let mut denied: Vec<PathBuf> = CREDENTIAL_PATHS.iter().map(PathBuf::from).collect();
    // Named even before they exist, so a file created during the run is covered too.
    let db = paths.db.to_string_lossy().into_owned();
    denied.extend([
        paths.config_file.clone(),
        paths.env_file.clone(),
        paths.db.clone(),
        PathBuf::from(format!("{db}-wal")),
        PathBuf::from(format!("{db}-shm")),
        PathBuf::from(format!("{db}-journal")),
        paths.log_dir.clone(),
        paths.bridge_socket.clone(),
    ]);
    let mut pending = vec![paths.home.clone()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            if keep.contains(&child) {
                continue;
            }
            if keep.iter().any(|k| k.starts_with(&child)) {
                pending.push(child);
            } else if !denied.contains(&child) {
                denied.push(child);
            }
        }
    }
    denied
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
    fn owner_tools_include_the_sandboxed_shell_but_no_blanket_writes() {
        assert!(OWNER_BUILTIN_TOOLS.contains(&"Bash"));
        assert!(OWNER_BUILTIN_TOOLS.contains(&"Task"));
        for tool in ["Edit", "Write", "WebFetch", "WebSearch"] {
            assert!(!OWNER_BUILTIN_TOOLS.contains(&tool), "{tool}");
        }
    }

    fn allowlist() -> ConnectorAllowlist {
        ConnectorAllowlist {
            allowed: vec![
                "mcp__slack__slack_read_thread".into(),
                "mcp__x__both".into(),
            ],
            denied: vec![
                "mcp__slack__slack_send_message".into(),
                "mcp__x__both".into(),
            ],
        }
    }

    struct Owner {
        allowed_tools: Vec<String>,
        disallowed_tools: Vec<String>,
        writable_dir: PathBuf,
        deny_read: Vec<PathBuf>,
        shell_deny_read: Vec<PathBuf>,
        shell_allow_read: Vec<PathBuf>,
        outside_reads: bool,
    }

    fn owner_grant(setup: LaneSetup) -> Owner {
        let ToolGrant::Owner {
            allowed_tools,
            disallowed_tools,
            writable_dir,
            deny_read,
            shell_deny_read,
            shell_allow_read,
            outside_reads,
        } = setup.grant
        else {
            panic!("owner grant expected");
        };
        Owner {
            allowed_tools,
            disallowed_tools,
            writable_dir,
            deny_read,
            shell_deny_read,
            shell_allow_read,
            outside_reads,
        }
    }

    #[test]
    fn owner_only_work_gets_web_and_connector_reads() {
        let paths = Paths::under(Path::new("/nonexistent/standin"));
        let cwd = paths.runs_dir.join("r1");
        let setup = owner_lane(
            &config(),
            &paths,
            &allowlist(),
            &cwd,
            OwnerContent::OwnerOnly,
        );
        assert_eq!(setup.lane, Lane::Owner);
        assert_eq!(setup.model.model, "claude-opus-5-5");
        assert_eq!(setup.model.effort, Effort::Medium);
        assert_eq!(setup.budget_usd, 4.0);
        assert_eq!(setup.cwd, cwd);
        let grant = owner_grant(setup);
        assert!(grant.outside_reads);
        for tool in [
            "Bash",
            "WebFetch",
            "WebSearch",
            "mcp__slack__slack_read_thread",
        ] {
            assert!(grant.allowed_tools.iter().any(|t| t == tool), "{tool}");
        }
        assert!(!grant.allowed_tools.iter().any(|t| t == "mcp__x__both"));
        assert!(
            !grant
                .allowed_tools
                .iter()
                .any(|t| t == "mcp__slack__slack_send_message")
        );
        assert_eq!(
            grant.disallowed_tools,
            ["mcp__slack__slack_send_message", "mcp__x__both"]
        );
        assert_eq!(grant.writable_dir, cwd);
    }

    #[test]
    fn mixed_work_drops_web_and_every_connector_tool() {
        let paths = Paths::under(Path::new("/nonexistent/standin"));
        let cwd = paths.runs_dir.join("r1");
        let grant = owner_grant(owner_lane(
            &config(),
            &paths,
            &allowlist(),
            &cwd,
            OwnerContent::Mixed,
        ));
        assert!(!grant.outside_reads);
        assert_eq!(
            grant.allowed_tools,
            ["Bash", "Read", "Grep", "Glob", "Task", "TodoWrite"]
        );
        // Denied by name, so an allow rule in the owner's own settings cannot bring them back.
        assert_eq!(
            grant.disallowed_tools,
            [
                "mcp__slack__slack_send_message",
                "mcp__x__both",
                "WebSearch",
                "WebFetch",
                "mcp__slack__slack_read_thread",
            ]
        );
    }

    #[test]
    fn owner_runs_cannot_read_standins_home_or_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(&dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        std::fs::write(&paths.config_file, "x").unwrap();
        std::fs::write(&paths.env_file, "SLACK_TOKEN=x").unwrap();
        std::fs::write(&paths.db, "").unwrap();
        let cwd = paths.runs_dir.join("mine");
        let other_run = paths.runs_dir.join("other");
        let other_tree = paths.worktrees_dir.join("g-r-1");
        let clone = paths.repos_dir.join("g-r.git");
        for d in [&cwd, &other_run, &other_tree, &clone] {
            std::fs::create_dir_all(d).unwrap();
        }
        let grant = owner_grant(owner_lane(
            &config(),
            &paths,
            &allowlist(),
            &cwd,
            OwnerContent::OwnerOnly,
        ));
        for denied in [
            &paths.config_file,
            &paths.env_file,
            &paths.db,
            &paths.log_dir,
            &paths.bridge_socket,
            &other_run,
            &paths.worktrees_dir,
        ] {
            assert!(grant.deny_read.contains(denied), "{}", denied.display());
        }
        for path in CREDENTIAL_PATHS {
            assert!(grant.deny_read.contains(&PathBuf::from(path)), "{path}");
        }
        // The run's own directory, the folders that hold it, and the clones its worktree reads
        // stay readable to the file tools.
        for open in [&cwd, &paths.runs_dir, &paths.state_dir, &paths.home, &clone] {
            assert!(
                !grant.deny_read.iter().any(|d| open.starts_with(d)),
                "{}",
                open.display()
            );
        }
        // The shell is kept out of the whole home except its own directory and the clones.
        assert_eq!(grant.shell_deny_read, std::slice::from_ref(&paths.home));
        assert_eq!(grant.shell_allow_read, [cwd, paths.repos_dir.clone()]);
    }

    #[test]
    fn a_worktree_run_cannot_read_other_worktrees_or_runs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(&dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        let cwd = paths.worktrees_dir.join("mine");
        let other_tree = paths.worktrees_dir.join("theirs");
        let run = paths.runs_dir.join("r1");
        for d in [&cwd, &other_tree, &run] {
            std::fs::create_dir_all(d).unwrap();
        }
        let grant = owner_grant(owner_lane(
            &config(),
            &paths,
            &allowlist(),
            &cwd,
            OwnerContent::Mixed,
        ));
        assert!(grant.deny_read.contains(&other_tree));
        assert!(grant.deny_read.contains(&paths.runs_dir));
        assert!(!grant.deny_read.iter().any(|d| cwd.starts_with(d)));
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
