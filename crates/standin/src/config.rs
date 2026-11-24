//! Configuration: where standin keeps its files, and the settings in `config.toml`.
//!
//! Owner: the config and secrets engineer (also owns `secrets.rs`).
//! Implements no trait from `traits.rs`. Everything else reads `Config` and `Paths`.
//!
//! Where files live:
//! - `STANDIN_HOME` when it is set (development runs point it at the checkout),
//! - otherwise `~/Library/Application Support/Standin` on macOS,
//! - otherwise `$XDG_CONFIG_HOME/standin` or `~/.config/standin` on other platforms.
//!
//! Inside that home: `config.toml`, the `.env` secrets fallback, and the `state/` directory with
//! the database, logs, run directories, worktrees, the bridge socket and the `PAUSE` file.
//!
//! Loading rules, ported from v1 `src/config.ts`:
//! - An unknown key anywhere is an error, because a typo such as `polcy` would otherwise fall back
//!   to defaults silently.
//! - Every problem is collected and reported in one error, so the owner fixes the setup in one pass.
//! - Paths must be absolute or start with `~/`, because the daemon's working directory is not
//!   predictable.
//! - Secrets never live in `config.toml`; see `secrets.rs`.

#![allow(unused_variables)] // Stubs: remove once implemented.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::model::{ActionKind, ModelSpec, PolicyDecision};

/// The config file name inside the home directory.
pub const CONFIG_FILE: &str = "config.toml";
/// The secrets fallback file name inside the home directory.
pub const ENV_FILE: &str = ".env";
/// Environment variable that overrides the home directory.
pub const HOME_ENV: &str = "STANDIN_HOME";

/// A configuration problem. `Invalid` lists every problem found, one per line.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path} does not exist; run `standin install` or copy config.example.toml there")]
    Missing { path: PathBuf },
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not valid TOML: {message}")]
    Syntax { path: PathBuf, message: String },
    #[error("invalid configuration:\n{}", .problems.join("\n"))]
    Invalid { problems: Vec<String> },
    #[error("cannot find the home directory: neither {HOME_ENV} nor HOME is set")]
    NoHome,
}

/// Every file and directory standin uses, resolved once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// The home directory: `STANDIN_HOME` or the platform default.
    pub home: PathBuf,
    pub config_file: PathBuf,
    pub env_file: PathBuf,
    /// `home/state`. Created with mode 0700.
    pub state_dir: PathBuf,
    /// `state/standin.db`.
    pub db: PathBuf,
    /// `state/logs`.
    pub log_dir: PathBuf,
    /// `state/runs`: one empty directory per owner lane run that has no repository.
    pub runs_dir: PathBuf,
    /// `state/repos`: managed bare clones.
    pub repos_dir: PathBuf,
    /// `state/worktrees`: worktrees for owner lane runs and prepared changes.
    pub worktrees_dir: PathBuf,
    /// `state/bridge.sock`: the Unix socket between `mcp-read` and the daemon. Mode 0600.
    pub bridge_socket: PathBuf,
    /// `state/PAUSE`: while it exists, no new runs or actions start.
    pub pause_file: PathBuf,
}

impl Paths {
    /// Resolves paths from an environment lookup, so tests can pass a fake environment.
    /// `env` returns the value of a variable, or `None` when it is unset or empty.
    pub fn resolve(env: &dyn Fn(&str) -> Option<String>) -> Result<Paths, ConfigError> {
        todo!()
    }

    /// Builds every path under an explicit home directory.
    pub fn under(home: &Path) -> Paths {
        let state = home.join("state");
        Paths {
            home: home.to_path_buf(),
            config_file: home.join(CONFIG_FILE),
            env_file: home.join(ENV_FILE),
            db: state.join("standin.db"),
            log_dir: state.join("logs"),
            runs_dir: state.join("runs"),
            repos_dir: state.join("repos"),
            worktrees_dir: state.join("worktrees"),
            bridge_socket: state.join("bridge.sock"),
            pause_file: state.join("PAUSE"),
            state_dir: state,
        }
    }

    /// Creates the state directories with owner-only permissions. Safe to call again.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        todo!()
    }
}

/// Everything in `config.toml`. Every field has a default except the owner's ids.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub owner: OwnerConfig,
    #[serde(default)]
    pub slack: SlackConfig,
    #[serde(default)]
    pub gitlab: GitlabConfig,
    #[serde(default)]
    pub trust: TrustConfig,
    #[serde(default)]
    pub poll: PollConfig,
    #[serde(default)]
    pub models: ModelsConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub power: PowerConfig,
    #[serde(default)]
    pub style: StyleConfig,
    #[serde(default)]
    pub git: GitConfig,
}

/// Who standin works for. Verified against every owner DM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerConfig {
    /// Slack member id of the owner, for example "U012ABC". Must match `^[UW][A-Z0-9]+$`.
    pub slack_user_id: String,
    /// Slack team id of the workspace, for example "T012ABC". Must match `^T[A-Z0-9]+$`.
    pub slack_team_id: String,
    /// GitLab username. When unset, the daemon reads it from `GET /user` at startup.
    #[serde(default)]
    pub gitlab_username: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlackConfig {
    /// User group ids ("S...") whose mentions count as mentions of the owner.
    #[serde(default)]
    pub group_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitlabConfig {
    /// Host only, without scheme or path, for example "gitlab.com". `None` turns GitLab off.
    #[serde(default = "default_gitlab_host")]
    pub host: Option<String>,
    /// Project path prefixes standin may act on and read through the bridge, for example
    /// ["mygroup/"]. Empty means every project the token can see.
    #[serde(default)]
    pub projects: Vec<String>,
}

fn default_gitlab_host() -> Option<String> {
    Some("gitlab.com".to_owned())
}

impl Default for GitlabConfig {
    fn default() -> Self {
        GitlabConfig {
            host: default_gitlab_host(),
            projects: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrustConfig {
    /// Slack user ids and GitLab usernames of `Trust::Trusted` people.
    #[serde(default)]
    pub people: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PollConfig {
    /// Minutes between Slack `search.messages` safety sweeps. Default 30.
    #[serde(default = "default_sweep_minutes")]
    pub slack_sweep_minutes: u32,
    /// How far back each sweep looks, in hours. Default 24.
    #[serde(default = "default_sweep_lookback_hours")]
    pub slack_sweep_lookback_hours: u32,
    /// Minutes between GitLab polls. Default 10.
    #[serde(default = "default_gitlab_minutes")]
    pub gitlab_minutes: u32,
}

fn default_sweep_minutes() -> u32 {
    30
}
fn default_sweep_lookback_hours() -> u32 {
    24
}
fn default_gitlab_minutes() -> u32 {
    10
}

impl Default for PollConfig {
    fn default() -> Self {
        PollConfig {
            slack_sweep_minutes: default_sweep_minutes(),
            slack_sweep_lookback_hours: default_sweep_lookback_hours(),
            gitlab_minutes: default_gitlab_minutes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelsConfig {
    /// Owner lane model. Default `claude-opus-5-5` with effort `medium`.
    #[serde(default)]
    pub owner: ModelSpec,
    /// Research lane model. Default `claude-opus-5-5` with effort `medium`.
    #[serde(default)]
    pub research: ModelSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// Claude runs at once. Default 2. Owner lane work always goes first.
    #[serde(default = "default_parallel_runs")]
    pub parallel_runs: u32,
    /// `--max-budget-usd` for one owner lane run. Default 5.
    #[serde(default = "default_owner_run_usd")]
    pub owner_run_usd: f64,
    /// `--max-budget-usd` for one research lane run. Default 2.
    #[serde(default = "default_research_run_usd")]
    pub research_run_usd: f64,
    /// A session is retired when its total cost passes this. Default 10.
    #[serde(default = "default_session_usd")]
    pub session_usd: f64,
    /// Spend cap per rolling 24 hours. standin pauses when it is reached. Default 50.
    #[serde(default = "default_daily_usd")]
    pub daily_usd: f64,
    /// Run cap per rolling 24 hours. standin pauses when it is reached. Default 200.
    #[serde(default = "default_runs_per_day")]
    pub runs_per_day: u32,
    /// A run is killed after this many minutes. Default 15.
    #[serde(default = "default_run_timeout_minutes")]
    pub run_timeout_minutes: u32,
}

fn default_parallel_runs() -> u32 {
    2
}
fn default_owner_run_usd() -> f64 {
    5.0
}
fn default_research_run_usd() -> f64 {
    2.0
}
fn default_session_usd() -> f64 {
    10.0
}
fn default_daily_usd() -> f64 {
    50.0
}
fn default_runs_per_day() -> u32 {
    200
}
fn default_run_timeout_minutes() -> u32 {
    15
}

impl Default for LimitsConfig {
    fn default() -> Self {
        LimitsConfig {
            parallel_runs: default_parallel_runs(),
            owner_run_usd: default_owner_run_usd(),
            research_run_usd: default_research_run_usd(),
            session_usd: default_session_usd(),
            daily_usd: default_daily_usd(),
            runs_per_day: default_runs_per_day(),
            run_timeout_minutes: default_run_timeout_minutes(),
        }
    }
}

/// Changes to the default policy table.
///
/// Any action kind may be made stricter. Only `push_standin_branch` may be loosened, to `auto`.
/// Slack posts as the owner stay `ask` at least, and refused kinds stay refused, whatever this says.
/// `policy.rs` enforces these rules and `load` reports a violation as a problem.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyConfig {
    /// Per action kind, the decision to use instead of the default.
    #[serde(default)]
    pub overrides: BTreeMap<ActionKind, PolicyDecision>,
}

/// When to hold the IOKit assertion that stops idle sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KeepAwake {
    /// Only while the Mac is on AC power.
    #[default]
    OnPower,
    Always,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PowerConfig {
    #[serde(default)]
    pub keep_awake: KeepAwake,
}

/// How text that only the owner reads is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStyle {
    /// Terse fragments, no filler. The v1 default.
    #[default]
    Caveman,
    /// Normal short prose.
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StyleConfig {
    /// Style of answers and summaries in the owner's DM. Text posted to other people is never
    /// written in caveman style.
    #[serde(default)]
    pub owner_replies: ReplyStyle,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    /// SSH public key used to sign commits standin makes. `None` makes unsigned commits.
    /// Absolute or starting with `~/`.
    #[serde(default)]
    pub signing_key: Option<PathBuf>,
}

/// Reads and validates `paths.config_file`. Reports every problem at once in
/// `ConfigError::Invalid`.
pub fn load(paths: &Paths) -> Result<Config, ConfigError> {
    todo!()
}

/// Parses and validates config text. Separate from `load` so tests need no files.
/// `home` expands a leading `~/` in path settings.
pub fn parse(text: &str, home: &Path) -> Result<Config, ConfigError> {
    todo!()
}

/// Checks values serde cannot: id formats, host shape, positive limits, absolute paths, and the
/// policy override rules. Returns one line per problem.
pub fn validate(config: &Config) -> Vec<String> {
    todo!()
}

/// The commented example written by `standin install` and shipped as `config.example.toml`.
pub fn example_toml() -> &'static str {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_live_under_home() {
        let paths = Paths::under(Path::new("/h"));
        assert_eq!(paths.config_file, Path::new("/h/config.toml"));
        assert_eq!(paths.db, Path::new("/h/state/standin.db"));
        assert_eq!(paths.pause_file, Path::new("/h/state/PAUSE"));
    }

    #[test]
    fn defaults_match_the_design() {
        let poll = PollConfig::default();
        assert_eq!(poll.slack_sweep_minutes, 30);
        assert_eq!(poll.gitlab_minutes, 10);
        assert_eq!(LimitsConfig::default().parallel_runs, 2);
        assert_eq!(ModelsConfig::default().owner.model, "claude-opus-5-5");
        assert_eq!(KeepAwake::default(), KeepAwake::OnPower);
        assert_eq!(ReplyStyle::default(), ReplyStyle::Caveman);
    }

    #[test]
    fn minimal_toml_deserializes_with_defaults() {
        let config: Config = toml::from_str(
            r#"
            [owner]
            slack_user_id = "U1"
            slack_team_id = "T1"
            "#,
        )
        .unwrap();
        assert_eq!(config.gitlab.host.as_deref(), Some("gitlab.com"));
        assert!(config.policy.overrides.is_empty());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let result: Result<Config, _> = toml::from_str(
            r#"
            [owner]
            slack_user_id = "U1"
            slack_team_id = "T1"
            [polcy]
            "#,
        );
        assert!(result.is_err());
    }
}
