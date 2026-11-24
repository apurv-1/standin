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
//!   That is why `parse` walks the TOML table by hand instead of letting serde stop at the first
//!   problem.
//! - Paths must be absolute or start with `~/`, because the daemon's working directory is not
//!   predictable.
//! - Secrets never live in `config.toml`; see `secrets.rs`. A value that looks like a token is
//!   reported as a problem, and problem lines never repeat a setting's value.
//!
//! The serde derives on `Config` still work, so `toml::from_str::<Config>` reads the same file
//! shape. It stops at the first problem and skips the format checks, so the daemon uses `load`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::model::{ActionKind, Effort, ModelSpec, PolicyDecision};

/// The config file name inside the home directory.
pub const CONFIG_FILE: &str = "config.toml";
/// The secrets fallback file name inside the home directory.
pub const ENV_FILE: &str = ".env";
/// Environment variable that overrides the home directory.
pub const HOME_ENV: &str = "STANDIN_HOME";

/// The example shipped at the repository root, written by `standin install` and by the app's Open
/// Config Folder.
const EXAMPLE_TOML: &str = include_str!("../../../config.example.toml");

/// A configuration problem. `Invalid` lists every problem found, one per line.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "{path} does not exist; choose Open Config Folder in the Standin menu to create it, or copy \
         config.example.toml there"
    )]
    Missing { path: PathBuf },
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not valid TOML: {message}")]
    Syntax { path: PathBuf, message: String },
    #[error("{}", format_problems(.problems))]
    Invalid { problems: Vec<String> },
    #[error("cannot find the home directory: neither {HOME_ENV} nor HOME is set")]
    NoHome,
    #[error("{HOME_ENV} must be an absolute path or start with \"~/\"")]
    HomeNotAbsolute,
}

fn format_problems(problems: &[String]) -> String {
    let mut text = format!("standin configuration has {} problem(s):", problems.len());
    for problem in problems {
        text.push_str("\n  - ");
        text.push_str(problem);
    }
    text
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
        resolve_home(env, cfg!(target_os = "macos")).map(|home| Paths::under(&home))
    }

    /// Resolves paths from the real process environment.
    pub fn from_process_env() -> Result<Paths, ConfigError> {
        Paths::resolve(&|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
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
    ///
    /// The home directory is created when missing but its mode is left alone when it exists,
    /// because development runs point it at the checkout. The state directory is always tightened
    /// to 0700, since it holds the database, run transcripts and the bridge socket.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        create_private_dir(&self.home)?;
        for dir in [
            &self.state_dir,
            &self.log_dir,
            &self.runs_dir,
            &self.repos_dir,
            &self.worktrees_dir,
        ] {
            create_private_dir(dir)?;
        }
        restrict_to_owner(&self.state_dir)
    }
}

/// Picks the home directory. `macos` is a parameter so tests cover both platforms.
fn resolve_home(env: &dyn Fn(&str) -> Option<String>, macos: bool) -> Result<PathBuf, ConfigError> {
    let user_home = env("HOME").map(PathBuf::from);
    if let Some(value) = env(HOME_ENV) {
        let expanded = match user_home.as_deref() {
            Some(home) => expand_tilde(&value, home),
            None => PathBuf::from(&value),
        };
        if !expanded.is_absolute() {
            return Err(ConfigError::HomeNotAbsolute);
        }
        return Ok(expanded);
    }
    if !macos && let Some(xdg) = env("XDG_CONFIG_HOME").map(PathBuf::from) {
        // The XDG spec says a relative value must be ignored.
        if xdg.is_absolute() {
            return Ok(xdg.join("standin"));
        }
    }
    let home = user_home
        .filter(|home| home.is_absolute())
        .ok_or(ConfigError::NoHome)?;
    if macos {
        Ok(home.join("Library/Application Support/Standin"))
    } else {
        Ok(home.join(".config/standin"))
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn restrict_to_owner(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Expands a leading `~` or `~/` with `home`. Other paths come back unchanged.
pub fn expand_tilde(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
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
    /// The folder that holds the owner's own checkouts, for example "~/code". Owner lane runs may
    /// look there to find a repository by name. `None` means standin only uses its managed clones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_dir: Option<PathBuf>,
    /// The `claude` CLI the daemon starts, for an install outside the folders the app adds to
    /// PATH, such as one under nvm, volta or asdf. `None` means `claude` on PATH.
    /// `STANDIN_CLAUDE_BIN` wins over it when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_bin: Option<PathBuf>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    /// In TOML, `host = ""` turns GitLab off, because TOML has no null.
    #[serde(default = "default_gitlab_host", with = "host_serde")]
    #[schemars(with = "Option<String>")]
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

/// `host = ""` in TOML means `None`, and `None` is written back as `""`.
mod host_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.as_deref().unwrap_or(""))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        let value = Option::<String>::deserialize(deserializer)?;
        Ok(value
            .map(|host| host.trim().to_owned())
            .filter(|host| !host.is_empty()))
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
    /// Conversations, runs and cache entries older than this many days are deleted, along with
    /// Claude's transcripts for standin's runs. The audit log is kept. Default 30.
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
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
fn default_retention_days() -> u32 {
    30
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
            retention_days: default_retention_days(),
        }
    }
}

/// Changes to the default policy table.
///
/// In TOML this is the `[policy]` table itself, one action kind per key, for example
/// `gitlab_note = "refuse"`.
///
/// Any action kind may be made stricter. Only `push_standin_branch` may be loosened, to `auto`.
/// Slack posts as the owner stay `ask` at least, and refused kinds stay refused, whatever this says.
/// `policy.rs` enforces these rules and `load` reports a violation as a problem.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct PolicyConfig {
    /// Per action kind, the decision to use instead of the default.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key: Option<PathBuf>,
}

// ---------------------------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------------------------

/// Reads and validates `paths.config_file`. Reports every problem at once in
/// `ConfigError::Invalid`. A leading `~/` in path settings expands with `HOME`.
pub fn load(paths: &Paths) -> Result<Config, ConfigError> {
    let text = match std::fs::read_to_string(&paths.config_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigError::Missing {
                path: paths.config_file.clone(),
            });
        }
        Err(source) => {
            return Err(ConfigError::Read {
                path: paths.config_file.clone(),
                source,
            });
        }
    };
    let user_home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or(ConfigError::NoHome)?;
    parse(&text, &user_home).map_err(|error| match error {
        ConfigError::Syntax { message, .. } => ConfigError::Syntax {
            path: paths.config_file.clone(),
            message,
        },
        other => other,
    })
}

/// Parses and validates config text. Separate from `load` so tests need no files.
/// `home` expands a leading `~/` in path settings.
pub fn parse(text: &str, home: &Path) -> Result<Config, ConfigError> {
    let root: Table = text
        .parse()
        .map_err(|error: toml::de::Error| ConfigError::Syntax {
            path: PathBuf::from(CONFIG_FILE),
            // The parser quotes the offending line, which could hold a pasted token.
            message: crate::secrets::redact(error.to_string().trim_end()),
        })?;

    let mut reader = Reader {
        problems: Vec::new(),
        home,
    };
    reader.find_tokens(&Value::Table(root.clone()), "");
    let config = reader.config(&root);

    // A setting the reader already complained about was replaced by its default, so the format
    // checks would only repeat the complaint in other words.
    let reported: BTreeSet<String> = reader.problems.iter().map(|p| p.path.clone()).collect();
    let mut problems: Vec<String> = reader.problems.iter().map(Problem::line).collect();
    problems.extend(
        check(&config)
            .into_iter()
            .filter(|problem| {
                !reported.iter().any(|path| {
                    problem.path == *path || problem.path.starts_with(&format!("{path}."))
                })
            })
            .map(|problem| problem.line()),
    );

    if problems.is_empty() {
        Ok(config)
    } else {
        Err(ConfigError::Invalid { problems })
    }
}

/// Checks values serde cannot: id formats, host shape, positive limits, absolute paths, and the
/// policy override rules. Returns one line per problem.
pub fn validate(config: &Config) -> Vec<String> {
    check(config).iter().map(Problem::line).collect()
}

/// The commented example written by `standin install` and shipped as `config.example.toml`.
pub fn example_toml() -> &'static str {
    EXAMPLE_TOML
}

/// One problem, keyed by the dotted setting path so duplicates can be dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    path: String,
    message: String,
}

impl Problem {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Problem {
        Problem {
            path: path.into(),
            message: message.into(),
        }
    }

    fn line(&self) -> String {
        format!("{} {}", self.path, self.message)
    }
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

const TOP_LEVEL_KEYS: &[&str] = &[
    "owner",
    "slack",
    "gitlab",
    "trust",
    "poll",
    "models",
    "limits",
    "policy",
    "power",
    "style",
    "git",
    "work_dir",
    "claude_bin",
];
const OWNER_KEYS: &[&str] = &["slack_user_id", "slack_team_id", "gitlab_username"];
const SLACK_KEYS: &[&str] = &["group_ids"];
const GITLAB_KEYS: &[&str] = &["host", "projects"];
const TRUST_KEYS: &[&str] = &["people"];
const POLL_KEYS: &[&str] = &[
    "slack_sweep_minutes",
    "slack_sweep_lookback_hours",
    "gitlab_minutes",
];
const MODELS_KEYS: &[&str] = &["owner", "research"];
const MODEL_SPEC_KEYS: &[&str] = &["model", "effort"];
const LIMITS_KEYS: &[&str] = &[
    "parallel_runs",
    "owner_run_usd",
    "research_run_usd",
    "session_usd",
    "daily_usd",
    "runs_per_day",
    "run_timeout_minutes",
    "retention_days",
];
const POWER_KEYS: &[&str] = &["keep_awake"];
const STYLE_KEYS: &[&str] = &["owner_replies"];
const GIT_KEYS: &[&str] = &["signing_key"];

/// Every action kind by its config name. A test checks each name parses.
const ACTION_KINDS: &[&str] = &[
    "dm_owner",
    "slack_reply",
    "slack_post",
    "gitlab_note",
    "mr_approve",
    "push_standin_branch",
    "push_review_branch",
    "mr_open",
    "mr_merge",
    "delete",
    "force_push",
    "change_settings",
];
const DECISIONS: &[&str] = &["auto", "ask", "refuse"];
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const KEEP_AWAKE: &[&str] = &["on_power", "always", "never"];
const REPLY_STYLES: &[&str] = &["caveman", "plain"];

/// Walks the raw TOML table, collects problems, and fills defaults where a value is missing or
/// unusable.
struct Reader<'a> {
    problems: Vec<Problem>,
    home: &'a Path,
}

impl Reader<'_> {
    fn problem(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.problems.push(Problem::new(path, message));
    }

    fn check_keys(&mut self, table: &Table, prefix: &str, known: &[&str]) {
        for key in table.keys() {
            if !known.contains(&key.as_str()) {
                self.problem(join(prefix, key), "is not a known setting");
            }
        }
    }

    /// The sub-table at `key`, with its unknown keys reported. `None` when absent or not a table.
    fn section<'t>(
        &mut self,
        table: &'t Table,
        prefix: &str,
        key: &str,
        known: &[&str],
    ) -> Option<&'t Table> {
        let path = join(prefix, key);
        match table.get(key) {
            None => None,
            Some(Value::Table(section)) => {
                self.check_keys(section, &path, known);
                Some(section)
            }
            Some(_) => {
                self.problem(path, "must be a table");
                None
            }
        }
    }

    fn string(&mut self, table: Option<&Table>, prefix: &str, key: &str) -> Option<String> {
        match table?.get(key)? {
            Value::String(value) => Some(value.trim().to_owned()),
            _ => {
                self.problem(join(prefix, key), "must be a string");
                None
            }
        }
    }

    fn whole(&mut self, table: Option<&Table>, prefix: &str, key: &str) -> Option<u32> {
        match table?.get(key)? {
            Value::Integer(value) => match u32::try_from(*value) {
                Ok(value) => Some(value),
                Err(_) => {
                    self.problem(join(prefix, key), "must be a whole number of at least 0");
                    None
                }
            },
            _ => {
                self.problem(join(prefix, key), "must be a whole number");
                None
            }
        }
    }

    fn number(&mut self, table: Option<&Table>, prefix: &str, key: &str) -> Option<f64> {
        match table?.get(key)? {
            Value::Integer(value) => Some(*value as f64),
            Value::Float(value) => Some(*value),
            _ => {
                self.problem(join(prefix, key), "must be a number");
                None
            }
        }
    }

    fn strings(&mut self, table: Option<&Table>, prefix: &str, key: &str) -> Option<Vec<String>> {
        let value = table?.get(key)?;
        let items = match value {
            Value::Array(items) => items
                .iter()
                .map(|item| item.as_str().map(|s| s.trim().to_owned()))
                .collect::<Option<Vec<_>>>(),
            _ => None,
        };
        if items.is_none() {
            self.problem(join(prefix, key), "must be a list of strings");
        }
        items.map(dedupe)
    }

    /// A string that names one of `choices`, parsed into `T` through serde.
    fn choice<T: DeserializeOwned>(
        &mut self,
        table: Option<&Table>,
        prefix: &str,
        key: &str,
        choices: &[&str],
    ) -> Option<T> {
        let value = table?.get(key)?;
        let parsed = value
            .as_str()
            .filter(|name| choices.contains(name))
            .and_then(|name| Value::String(name.to_owned()).try_into::<T>().ok());
        if parsed.is_none() {
            self.problem(
                join(prefix, key),
                format!("must be one of {}", quoted(choices)),
            );
        }
        parsed
    }

    /// A path setting. `~/` expands with the user's home; the absolute check is in `check`.
    fn path(&mut self, table: Option<&Table>, prefix: &str, key: &str) -> Option<PathBuf> {
        let value = self.string(table, prefix, key)?;
        if value.is_empty() {
            self.problem(join(prefix, key), "must not be empty; leave it out instead");
            return None;
        }
        Some(expand_tilde(&value, self.home))
    }

    /// Reports any string anywhere in the file that looks like a token, without echoing it.
    fn find_tokens(&mut self, value: &Value, path: &str) {
        match value {
            Value::String(text) if crate::secrets::looks_like_token(text) => self.problem(
                path,
                "looks like a secret token; secrets belong in the Keychain or the .env file, \
                 never in config.toml",
            ),
            Value::Array(items) => {
                for item in items {
                    self.find_tokens(item, path);
                }
            }
            Value::Table(table) => {
                for (key, item) in table {
                    self.find_tokens(item, &join(path, key));
                }
            }
            _ => {}
        }
    }

    fn config(&mut self, root: &Table) -> Config {
        self.check_keys(root, "", TOP_LEVEL_KEYS);

        let owner = self.section(root, "", "owner", OWNER_KEYS);
        let owner_id = |reader: &mut Self, key: &str, example: &str| {
            let value = reader.string(owner, "owner", key);
            if value.is_none() && owner.is_none_or(|t| !t.contains_key(key)) {
                reader.problem(
                    join("owner", key),
                    format!("is required (for example \"{example}\")"),
                );
            }
            value.unwrap_or_default()
        };
        let slack_user_id = owner_id(self, "slack_user_id", "U012ABC");
        let slack_team_id = owner_id(self, "slack_team_id", "T012ABC");
        let gitlab_username = self
            .string(owner, "owner", "gitlab_username")
            .filter(|name| !name.is_empty());

        let slack = self.section(root, "", "slack", SLACK_KEYS);
        let group_ids = self
            .strings(slack, "slack", "group_ids")
            .unwrap_or_default();

        let gitlab = self.section(root, "", "gitlab", GITLAB_KEYS);
        let host = match self.string(gitlab, "gitlab", "host") {
            Some(host) if host.is_empty() => None,
            Some(host) => Some(host),
            None => default_gitlab_host(),
        };
        let projects = self
            .strings(gitlab, "gitlab", "projects")
            .unwrap_or_default();

        let trust = self.section(root, "", "trust", TRUST_KEYS);
        let people = self.strings(trust, "trust", "people").unwrap_or_default();

        let poll = self.section(root, "", "poll", POLL_KEYS);
        let defaults = PollConfig::default();
        let poll = PollConfig {
            slack_sweep_minutes: self
                .whole(poll, "poll", "slack_sweep_minutes")
                .unwrap_or(defaults.slack_sweep_minutes),
            slack_sweep_lookback_hours: self
                .whole(poll, "poll", "slack_sweep_lookback_hours")
                .unwrap_or(defaults.slack_sweep_lookback_hours),
            gitlab_minutes: self
                .whole(poll, "poll", "gitlab_minutes")
                .unwrap_or(defaults.gitlab_minutes),
        };

        let models = self.section(root, "", "models", MODELS_KEYS);
        let models = ModelsConfig {
            owner: self.model_spec(models, "owner"),
            research: self.model_spec(models, "research"),
        };

        let limits = self.section(root, "", "limits", LIMITS_KEYS);
        let d = LimitsConfig::default();
        let limits = LimitsConfig {
            parallel_runs: self
                .whole(limits, "limits", "parallel_runs")
                .unwrap_or(d.parallel_runs),
            owner_run_usd: self
                .number(limits, "limits", "owner_run_usd")
                .unwrap_or(d.owner_run_usd),
            research_run_usd: self
                .number(limits, "limits", "research_run_usd")
                .unwrap_or(d.research_run_usd),
            session_usd: self
                .number(limits, "limits", "session_usd")
                .unwrap_or(d.session_usd),
            daily_usd: self
                .number(limits, "limits", "daily_usd")
                .unwrap_or(d.daily_usd),
            runs_per_day: self
                .whole(limits, "limits", "runs_per_day")
                .unwrap_or(d.runs_per_day),
            run_timeout_minutes: self
                .whole(limits, "limits", "run_timeout_minutes")
                .unwrap_or(d.run_timeout_minutes),
            retention_days: self
                .whole(limits, "limits", "retention_days")
                .unwrap_or(d.retention_days),
        };

        let policy = self.section(root, "", "policy", ACTION_KINDS);
        let mut overrides = BTreeMap::new();
        for name in ACTION_KINDS {
            let kind = Value::String((*name).to_owned()).try_into::<ActionKind>();
            let decision = self.choice::<PolicyDecision>(policy, "policy", name, DECISIONS);
            if let (Ok(kind), Some(decision)) = (kind, decision) {
                overrides.insert(kind, decision);
            }
        }

        let power = self.section(root, "", "power", POWER_KEYS);
        let keep_awake = self
            .choice(power, "power", "keep_awake", KEEP_AWAKE)
            .unwrap_or_default();

        let style = self.section(root, "", "style", STYLE_KEYS);
        let owner_replies = self
            .choice(style, "style", "owner_replies", REPLY_STYLES)
            .unwrap_or_default();

        let git = self.section(root, "", "git", GIT_KEYS);
        let signing_key = self.path(git, "git", "signing_key");

        let work_dir = self.path(Some(root), "", "work_dir");
        let claude_bin = self.path(Some(root), "", "claude_bin");

        Config {
            owner: OwnerConfig {
                slack_user_id,
                slack_team_id,
                gitlab_username,
            },
            slack: SlackConfig { group_ids },
            gitlab: GitlabConfig { host, projects },
            trust: TrustConfig { people },
            poll,
            models,
            limits,
            policy: PolicyConfig { overrides },
            power: PowerConfig { keep_awake },
            style: StyleConfig { owner_replies },
            git: GitConfig { signing_key },
            work_dir,
            claude_bin,
        }
    }

    fn model_spec(&mut self, models: Option<&Table>, key: &str) -> ModelSpec {
        let spec = models.and_then(|table| self.section(table, "models", key, MODEL_SPEC_KEYS));
        let prefix = join("models", key);
        let default = ModelSpec::default();
        ModelSpec {
            model: self.string(spec, &prefix, "model").unwrap_or(default.model),
            effort: self
                .choice::<Effort>(spec, &prefix, "effort", EFFORTS)
                .unwrap_or(default.effort),
        }
    }
}

fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

fn quoted(choices: &[&str]) -> String {
    choices
        .iter()
        .map(|choice| format!("\"{choice}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn regex(pattern: &str) -> Regex {
    // The patterns are constants in this file, and a test compiles every one of them.
    Regex::new(pattern).expect("constant regex")
}

static SLACK_USER_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^[UW][A-Z0-9]+$"));
static SLACK_TEAM_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^T[A-Z0-9]+$"));
static SLACK_GROUP_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^S[A-Z0-9]+$"));
// The host is used to build URLs, so it must be a bare host name with an optional port.
static HOST: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^[a-z0-9][a-z0-9.-]*(:\d{1,5})?$"));
static GITLAB_USERNAME: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^[A-Za-z0-9_.][A-Za-z0-9_.-]*$"));
static PROJECT_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^[A-Za-z0-9_.][A-Za-z0-9_./-]*$"));
// The model is passed to `claude --model`, so it must not look like a flag.
static MODEL_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Za-z0-9][A-Za-z0-9._:/@\[\]-]*$"));

/// Action kinds that are always refused, whatever config says.
const ALWAYS_REFUSED: [ActionKind; 4] = [
    ActionKind::MrMerge,
    ActionKind::Delete,
    ActionKind::ForcePush,
    ActionKind::ChangeSettings,
];

fn action_name(kind: ActionKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{kind:?}"))
}

fn check(config: &Config) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut add = |path: &str, message: String| problems.push(Problem::new(path, message));

    let owner = &config.owner;
    if !SLACK_USER_ID.is_match(&owner.slack_user_id) {
        add(
            "owner.slack_user_id",
            "must be a Slack member id, for example \"U012ABC\"".into(),
        );
    }
    if !SLACK_TEAM_ID.is_match(&owner.slack_team_id) {
        add(
            "owner.slack_team_id",
            "must be a Slack team id, for example \"T012ABC\"".into(),
        );
    }
    if let Some(name) = &owner.gitlab_username
        && !GITLAB_USERNAME.is_match(name)
    {
        add(
            "owner.gitlab_username",
            "must be a GitLab username without \"@\"".into(),
        );
    }

    // The ids go into search queries, so anything but a plain group id is refused.
    if !config
        .slack
        .group_ids
        .iter()
        .all(|id| SLACK_GROUP_ID.is_match(id))
    {
        add(
            "slack.group_ids",
            "must be a list of Slack user group ids, for example [\"S012ABC\"]".into(),
        );
    }

    if let Some(host) = &config.gitlab.host
        && !HOST.is_match(host)
    {
        add(
            "gitlab.host",
            "must be a host name without scheme or path, for example \"gitlab.com\", \
                 or \"\" to turn GitLab off"
                .into(),
        );
    }
    if !config
        .gitlab
        .projects
        .iter()
        .all(|project| PROJECT_PREFIX.is_match(project))
    {
        add(
            "gitlab.projects",
            "must be a list of project path prefixes, for example [\"mygroup/\"]".into(),
        );
    }

    if !config
        .trust
        .people
        .iter()
        .all(|person| SLACK_USER_ID.is_match(person) || GITLAB_USERNAME.is_match(person))
    {
        add(
            "trust.people",
            "must be a list of Slack member ids or GitLab usernames, for example \
             [\"U012ABC\", \"jdoe\"]"
                .into(),
        );
    }

    let poll = &config.poll;
    for (key, value, max) in [
        (
            "poll.slack_sweep_minutes",
            poll.slack_sweep_minutes,
            24 * 60,
        ),
        ("poll.gitlab_minutes", poll.gitlab_minutes, 24 * 60),
        (
            "poll.slack_sweep_lookback_hours",
            poll.slack_sweep_lookback_hours,
            7 * 24,
        ),
    ] {
        if value < 1 || value > max {
            add(key, format!("must be a whole number from 1 to {max}"));
        }
    }
    if u64::from(poll.slack_sweep_lookback_hours) * 60 < u64::from(poll.slack_sweep_minutes) {
        add(
            "poll.slack_sweep_lookback_hours",
            "must cover at least poll.slack_sweep_minutes, or messages between sweeps are missed"
                .into(),
        );
    }

    for (key, spec) in [
        ("models.owner.model", &config.models.owner),
        ("models.research.model", &config.models.research),
    ] {
        if !MODEL_ID.is_match(&spec.model) {
            add(
                key,
                "must be a model id or alias, for example \"claude-opus-5-5\"".into(),
            );
        }
    }

    let limits = &config.limits;
    if !(1..=16).contains(&limits.parallel_runs) {
        add(
            "limits.parallel_runs",
            "must be a whole number from 1 to 16".into(),
        );
    }
    if !(1..=24 * 60).contains(&limits.run_timeout_minutes) {
        add(
            "limits.run_timeout_minutes",
            "must be a whole number from 1 to 1440".into(),
        );
    }
    // A Slack sweep looks back up to `MAX_SWEEP_CATCH_UP_DAYS`. Events must outlive that window,
    // or a sweep would find them again as new.
    let min_days = crate::slack::intake::MAX_SWEEP_CATCH_UP_DAYS as u32 + 1;
    if !(min_days..=3650).contains(&limits.retention_days) {
        add(
            "limits.retention_days",
            format!("must be a whole number from {min_days} to 3650"),
        );
    }
    if limits.runs_per_day < 1 {
        add(
            "limits.runs_per_day",
            "must be at least 1; use `pause` to stop all runs".into(),
        );
    }
    let mut usd_ok = true;
    for (key, value) in [
        ("limits.owner_run_usd", limits.owner_run_usd),
        ("limits.research_run_usd", limits.research_run_usd),
        ("limits.session_usd", limits.session_usd),
        ("limits.daily_usd", limits.daily_usd),
    ] {
        if !(value.is_finite() && value > 0.0) {
            add(key, "must be a number above 0".into());
            usd_ok = false;
        }
    }
    if usd_ok {
        for (key, value) in [
            ("limits.owner_run_usd", limits.owner_run_usd),
            ("limits.research_run_usd", limits.research_run_usd),
        ] {
            if value > limits.daily_usd {
                add(key, "must not be more than limits.daily_usd".into());
            }
        }
    }

    for (&kind, &decision) in &config.policy.overrides {
        // The policy module owns the rule; this only picks a message that names the problem.
        if crate::policy::Policy::override_allowed(kind, decision) {
            continue;
        }
        let path = format!("policy.{}", action_name(kind));
        let message = if ALWAYS_REFUSED.contains(&kind) {
            "is always \"refuse\"; standin never does this for you"
        } else if matches!(kind, ActionKind::SlackReply | ActionKind::SlackPost) {
            "cannot be \"auto\"; posts as you always wait for your tap"
        } else {
            "cannot be \"auto\"; only push_standin_branch may be loosened"
        };
        add(&path, message.into());
    }

    for (key, path) in [
        ("git.signing_key", config.git.signing_key.as_ref()),
        ("work_dir", config.work_dir.as_ref()),
        ("claude_bin", config.claude_bin.as_ref()),
    ] {
        if let Some(path) = path
            && !path.is_absolute()
        {
            add(key, "must be an absolute path or start with \"~/\"".into());
        }
    }

    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        [owner]
        slack_user_id = "U1"
        slack_team_id = "T1"
    "#;

    fn home() -> &'static Path {
        Path::new("/Users/me")
    }

    fn problems(text: &str) -> Vec<String> {
        match parse(text, home()) {
            Err(ConfigError::Invalid { problems }) => problems,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/config")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn paths_live_under_home() {
        let paths = Paths::under(Path::new("/h"));
        assert_eq!(paths.config_file, Path::new("/h/config.toml"));
        assert_eq!(paths.env_file, Path::new("/h/.env"));
        assert_eq!(paths.db, Path::new("/h/state/standin.db"));
        assert_eq!(paths.pause_file, Path::new("/h/state/PAUSE"));
        assert_eq!(paths.bridge_socket, Path::new("/h/state/bridge.sock"));
    }

    #[test]
    fn standin_home_wins() {
        let env = env_of(&[("STANDIN_HOME", "/dev/standin"), ("HOME", "/Users/me")]);
        assert_eq!(resolve_home(&env, true).unwrap(), Path::new("/dev/standin"));
        let env = env_of(&[("STANDIN_HOME", "~/standin"), ("HOME", "/Users/me")]);
        assert_eq!(
            resolve_home(&env, false).unwrap(),
            Path::new("/Users/me/standin")
        );
    }

    #[test]
    fn relative_standin_home_is_refused() {
        let env = env_of(&[("STANDIN_HOME", "standin"), ("HOME", "/Users/me")]);
        assert!(matches!(
            resolve_home(&env, true),
            Err(ConfigError::HomeNotAbsolute)
        ));
    }

    #[test]
    fn macos_default_is_application_support() {
        let env = env_of(&[("HOME", "/Users/me"), ("XDG_CONFIG_HOME", "/x")]);
        assert_eq!(
            resolve_home(&env, true).unwrap(),
            Path::new("/Users/me/Library/Application Support/Standin")
        );
    }

    #[test]
    fn linux_uses_xdg_then_dot_config() {
        let env = env_of(&[("HOME", "/home/me"), ("XDG_CONFIG_HOME", "/xdg")]);
        assert_eq!(
            resolve_home(&env, false).unwrap(),
            Path::new("/xdg/standin")
        );
        let env = env_of(&[("HOME", "/home/me"), ("XDG_CONFIG_HOME", "relative")]);
        assert_eq!(
            resolve_home(&env, false).unwrap(),
            Path::new("/home/me/.config/standin")
        );
        let env = env_of(&[("HOME", "/home/me")]);
        assert_eq!(
            resolve_home(&env, false).unwrap(),
            Path::new("/home/me/.config/standin")
        );
    }

    #[test]
    fn no_home_is_an_error() {
        let env = env_of(&[]);
        assert!(matches!(resolve_home(&env, true), Err(ConfigError::NoHome)));
        assert!(matches!(Paths::resolve(&env), Err(ConfigError::NoHome)));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dirs_creates_private_state() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(&dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        paths.ensure_dirs().unwrap();
        for d in [
            &paths.state_dir,
            &paths.log_dir,
            &paths.runs_dir,
            &paths.repos_dir,
            &paths.worktrees_dir,
        ] {
            assert!(d.is_dir(), "{}", d.display());
        }
        let mode = std::fs::metadata(&paths.state_dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dirs_tightens_an_open_state_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir(&paths.state_dir).unwrap();
        std::fs::set_permissions(&paths.state_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        paths.ensure_dirs().unwrap();
        let mode = std::fs::metadata(&paths.state_dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn defaults_match_the_design() {
        let poll = PollConfig::default();
        assert_eq!(poll.slack_sweep_minutes, 30);
        assert_eq!(poll.slack_sweep_lookback_hours, 24);
        assert_eq!(poll.gitlab_minutes, 10);
        assert_eq!(LimitsConfig::default().parallel_runs, 2);
        assert_eq!(ModelsConfig::default().owner.model, "claude-opus-5-5");
        assert_eq!(ModelsConfig::default().research.effort, Effort::Medium);
        assert_eq!(KeepAwake::default(), KeepAwake::OnPower);
        assert_eq!(ReplyStyle::default(), ReplyStyle::Caveman);
    }

    #[test]
    fn minimal_toml_deserializes_with_defaults() {
        let config: Config = toml::from_str(MINIMAL).unwrap();
        assert_eq!(config.gitlab.host.as_deref(), Some("gitlab.com"));
        assert!(config.policy.overrides.is_empty());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let result: Result<Config, _> = toml::from_str(&format!("{MINIMAL}\n[polcy]\n"));
        assert!(result.is_err());
    }

    #[test]
    fn minimal_config_parses_with_every_default() {
        let config = parse(MINIMAL, home()).unwrap();
        assert_eq!(config.owner.slack_user_id, "U1");
        assert_eq!(config.owner.slack_team_id, "T1");
        assert_eq!(config.owner.gitlab_username, None);
        assert_eq!(config.gitlab, GitlabConfig::default());
        assert_eq!(config.poll, PollConfig::default());
        assert_eq!(config.models, ModelsConfig::default());
        assert_eq!(config.limits, LimitsConfig::default());
        assert_eq!(config.policy, PolicyConfig::default());
        assert_eq!(config.power.keep_awake, KeepAwake::OnPower);
        assert_eq!(config.style.owner_replies, ReplyStyle::Caveman);
        assert_eq!(config.git.signing_key, None);
        assert_eq!(config.work_dir, None);
        assert_eq!(config.claude_bin, None);
        assert!(config.trust.people.is_empty());
        assert!(config.slack.group_ids.is_empty());
    }

    #[test]
    fn full_fixture_sets_every_key() {
        let config = parse(&fixture("full.toml"), home()).unwrap();
        assert_eq!(config.owner.gitlab_username.as_deref(), Some("jdoe"));
        assert_eq!(config.slack.group_ids, ["S012ABC", "S034DEF"]);
        assert_eq!(
            config.gitlab.host.as_deref(),
            Some("gitlab.example.com:8443")
        );
        assert_eq!(config.gitlab.projects, ["mygroup/", "other/tool"]);
        assert_eq!(config.trust.people, ["U0TRUSTED", "teammate"]);
        assert_eq!(
            config.poll,
            PollConfig {
                slack_sweep_minutes: 15,
                slack_sweep_lookback_hours: 12,
                gitlab_minutes: 5,
            }
        );
        assert_eq!(config.models.owner.model, "claude-opus-5-5");
        assert_eq!(config.models.owner.effort, Effort::High);
        assert_eq!(config.models.research.model, "claude-sonnet-5");
        assert_eq!(config.models.research.effort, Effort::Low);
        assert_eq!(config.limits.parallel_runs, 3);
        assert_eq!(config.limits.owner_run_usd, 4.5);
        assert_eq!(config.limits.research_run_usd, 1.0);
        assert_eq!(config.limits.session_usd, 8.0);
        assert_eq!(config.limits.daily_usd, 40.0);
        assert_eq!(config.limits.runs_per_day, 150);
        assert_eq!(config.limits.run_timeout_minutes, 20);
        assert_eq!(config.limits.retention_days, 60);
        assert_eq!(
            config.policy.overrides,
            BTreeMap::from([
                (ActionKind::PushStandinBranch, PolicyDecision::Auto),
                (ActionKind::GitlabNote, PolicyDecision::Refuse),
                (ActionKind::MrApprove, PolicyDecision::Ask),
            ])
        );
        assert_eq!(config.power.keep_awake, KeepAwake::Always);
        assert_eq!(config.style.owner_replies, ReplyStyle::Plain);
        assert_eq!(
            config.git.signing_key.as_deref(),
            Some(Path::new("/Users/me/.ssh/id_ed25519.pub"))
        );
        assert_eq!(
            config.work_dir.as_deref(),
            Some(Path::new("/Users/me/code"))
        );
        assert_eq!(
            config.claude_bin.as_deref(),
            Some(Path::new("/Users/me/.volta/bin/claude"))
        );
    }

    #[test]
    fn serde_and_parse_agree_on_the_full_fixture() {
        // Paths stay unexpanded through serde, so compare a copy without them.
        let text = fixture("full.toml")
            .lines()
            .filter(|line| !line.contains('~') && !line.starts_with("[git]"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = parse(&text, home()).unwrap();
        let via_serde: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, via_serde);
    }

    #[test]
    fn config_round_trips_through_toml() {
        let config = parse(&fixture("full.toml"), home()).unwrap();
        let text = toml::to_string(&config).unwrap();
        assert_eq!(parse(&text, home()).unwrap(), config);

        let mut off = parse(MINIMAL, home()).unwrap();
        off.gitlab.host = None;
        let text = toml::to_string(&off).unwrap();
        assert_eq!(parse(&text, home()).unwrap(), off);
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        let found = problems(&fixture("many_problems.toml"));
        let expected = [
            "polcy is not a known setting",
            "owner.slack_user_id must be a Slack member id, for example \"U012ABC\"",
            "owner.slack_team_id is required (for example \"T012ABC\")",
            "slack.group_ids must be a list of Slack user group ids, for example [\"S012ABC\"]",
            "gitlab.host must be a host name without scheme or path, for example \"gitlab.com\", or \"\" to turn GitLab off",
            "gitlab.token is not a known setting",
            "gitlab.token looks like a secret token; secrets belong in the Keychain or the .env file, never in config.toml",
            "poll.gitlab_minutes must be a whole number",
            "poll.slack_sweep_minutes must be a whole number from 1 to 1440",
            "models.owner.effort must be one of \"low\", \"medium\", \"high\", \"xhigh\", \"max\"",
            "models.research.temperature is not a known setting",
            "models.research.model must be a model id or alias, for example \"claude-opus-5-5\"",
            "limits.daily_usd must be a number above 0",
            "limits.parallel_runs must be a whole number from 1 to 16",
            "policy.slack_reply cannot be \"auto\"; posts as you always wait for your tap",
            "policy.mr_merge is always \"refuse\"; standin never does this for you",
            "policy.gitlab_note cannot be \"auto\"; only push_standin_branch may be loosened",
            "power.keep_awake must be one of \"on_power\", \"always\", \"never\"",
            "work_dir must be an absolute path or start with \"~/\"",
            "trust must be a table",
        ];
        for line in expected {
            assert!(
                found.iter().any(|p| p == line),
                "missing {line:?} in {found:#?}"
            );
        }
        assert_eq!(found.len(), expected.len(), "{found:#?}");
    }

    #[test]
    fn problems_never_echo_values() {
        let text = format!("{MINIMAL}\n[gitlab]\nhost = \"https://secret-host.example/path\"\n");
        let found = problems(&text);
        assert!(
            found.iter().all(|p| !p.contains("secret-host")),
            "{found:?}"
        );
    }

    #[test]
    fn a_pasted_token_is_reported_without_its_value() {
        let text = format!("work_dir = \"xoxb-1234-abcd\"\n{MINIMAL}");
        let found = problems(&text);
        assert!(
            found
                .iter()
                .any(|p| p.starts_with("work_dir looks like a secret token"))
        );
        assert!(found.iter().all(|p| !p.contains("1234-abcd")), "{found:?}");
    }

    #[test]
    fn syntax_errors_redact_tokens() {
        let error = parse("[owner\nslack_user_id = \"xoxp-999-secret\"", home()).unwrap_err();
        let ConfigError::Syntax { message, .. } = &error else {
            panic!("expected Syntax, got {error:?}");
        };
        assert!(!message.contains("999-secret"), "{message}");
    }

    #[test]
    fn missing_owner_table_reports_both_ids() {
        let found = problems("");
        assert_eq!(
            found,
            [
                "owner.slack_user_id is required (for example \"U012ABC\")",
                "owner.slack_team_id is required (for example \"T012ABC\")",
            ]
        );
    }

    #[test]
    fn empty_host_turns_gitlab_off() {
        let text = format!("{MINIMAL}\n[gitlab]\nhost = \"\"\n");
        assert_eq!(parse(&text, home()).unwrap().gitlab.host, None);
        let via_serde: Config = toml::from_str(&text).unwrap();
        assert_eq!(via_serde.gitlab.host, None);
    }

    #[test]
    fn lists_are_trimmed_and_deduplicated() {
        let text = format!(
            "{MINIMAL}\n[slack]\ngroup_ids = [\"S1\", \" S1 \", \"S2\"]\n[trust]\npeople = [\"U9\", \"U9\"]\n"
        );
        let config = parse(&text, home()).unwrap();
        assert_eq!(config.slack.group_ids, ["S1", "S2"]);
        assert_eq!(config.trust.people, ["U9"]);
    }

    #[test]
    fn integers_are_accepted_for_dollar_limits() {
        let text = format!("{MINIMAL}\n[limits]\ndaily_usd = 20\nowner_run_usd = 2.5\n");
        let limits = parse(&text, home()).unwrap().limits;
        assert_eq!(limits.daily_usd, 20.0);
        assert_eq!(limits.owner_run_usd, 2.5);
    }

    #[test]
    fn run_budget_above_the_daily_cap_is_refused() {
        let text = format!("{MINIMAL}\n[limits]\ndaily_usd = 1\n");
        let found = problems(&text);
        assert_eq!(
            found,
            [
                "limits.owner_run_usd must not be more than limits.daily_usd",
                "limits.research_run_usd must not be more than limits.daily_usd",
            ]
        );
    }

    #[test]
    fn sweep_lookback_must_cover_the_interval() {
        let text = format!(
            "{MINIMAL}\n[poll]\nslack_sweep_minutes = 180\nslack_sweep_lookback_hours = 2\n"
        );
        assert_eq!(
            problems(&text),
            [
                "poll.slack_sweep_lookback_hours must cover at least poll.slack_sweep_minutes, or messages between sweeps are missed"
            ]
        );
    }

    #[test]
    fn negative_numbers_are_refused() {
        let text = format!("{MINIMAL}\n[limits]\nruns_per_day = -1\n");
        assert_eq!(
            problems(&text),
            ["limits.runs_per_day must be a whole number of at least 0"]
        );
    }

    #[test]
    fn model_ids_that_look_like_flags_are_refused() {
        let text =
            format!("{MINIMAL}\n[models.owner]\nmodel = \"--dangerously-skip-permissions\"\n");
        assert_eq!(
            problems(&text),
            ["models.owner.model must be a model id or alias, for example \"claude-opus-5-5\""]
        );
        let text = format!("{MINIMAL}\n[models.owner]\nmodel = \"claude-opus-5-5[1m]\"\n");
        assert!(parse(&text, home()).is_ok());
    }

    #[test]
    fn policy_rules() {
        let ok = format!(
            "{MINIMAL}\n[policy]\npush_standin_branch = \"auto\"\ndm_owner = \"auto\"\nmr_open = \"refuse\"\ndelete = \"refuse\"\n"
        );
        assert!(parse(&ok, home()).is_ok());
        let bad = format!(
            "{MINIMAL}\n[policy]\nslack_post = \"auto\"\nforce_push = \"ask\"\nmr_open = \"maybe\"\n"
        );
        assert_eq!(
            problems(&bad),
            [
                "policy.mr_open must be one of \"auto\", \"ask\", \"refuse\"",
                "policy.slack_post cannot be \"auto\"; posts as you always wait for your tap",
                "policy.force_push is always \"refuse\"; standin never does this for you",
            ]
        );
    }

    #[test]
    fn action_kind_names_all_parse() {
        for name in ACTION_KINDS {
            let kind: ActionKind = Value::String((*name).to_owned()).try_into().unwrap();
            assert_eq!(action_name(kind), *name);
        }
        for name in EFFORTS {
            let effort: Effort = Value::String((*name).to_owned()).try_into().unwrap();
            assert_eq!(effort.as_arg(), *name);
        }
        for name in KEEP_AWAKE {
            let _: KeepAwake = Value::String((*name).to_owned()).try_into().unwrap();
        }
        for name in REPLY_STYLES {
            let _: ReplyStyle = Value::String((*name).to_owned()).try_into().unwrap();
        }
    }

    #[test]
    fn all_regexes_compile() {
        for re in [
            &SLACK_USER_ID,
            &SLACK_TEAM_ID,
            &SLACK_GROUP_ID,
            &HOST,
            &GITLAB_USERNAME,
            &PROJECT_PREFIX,
            &MODEL_ID,
        ] {
            assert!(!re.as_str().is_empty());
        }
    }

    #[test]
    fn validate_checks_a_typed_config() {
        let mut config = parse(MINIMAL, home()).unwrap();
        assert!(validate(&config).is_empty());
        config.work_dir = Some(PathBuf::from("relative"));
        config.limits.session_usd = f64::NAN;
        assert_eq!(
            validate(&config),
            [
                "limits.session_usd must be a number above 0",
                "work_dir must be an absolute path or start with \"~/\"",
            ]
        );
    }

    #[test]
    fn retention_must_outlive_the_slack_sweep_window() {
        let mut config = parse(MINIMAL, home()).unwrap();
        config.limits.retention_days = 8;
        assert!(validate(&config).is_empty());
        config.limits.retention_days = 7;
        assert_eq!(
            validate(&config),
            ["limits.retention_days must be a whole number from 8 to 3650"]
        );
    }

    #[test]
    fn example_parses_and_matches_the_defaults() {
        let config = parse(example_toml(), home()).unwrap();
        assert_eq!(config.poll, PollConfig::default());
        assert_eq!(config.models, ModelsConfig::default());
        assert_eq!(config.limits, LimitsConfig::default());
        assert_eq!(config.power, PowerConfig::default());
        assert_eq!(config.style, StyleConfig::default());
        assert_eq!(config.gitlab.host.as_deref(), Some("gitlab.com"));
        assert!(config.policy.overrides.is_empty());
    }

    #[test]
    fn load_reports_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        assert!(matches!(load(&paths), Err(ConfigError::Missing { .. })));
    }

    #[test]
    fn load_names_the_file_in_syntax_errors() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::write(&paths.config_file, "[owner").unwrap();
        match load(&paths) {
            Err(ConfigError::Syntax { path, .. }) => assert_eq!(path, paths.config_file),
            other => panic!("expected Syntax, got {other:?}"),
        }
    }

    #[test]
    fn invalid_error_lists_each_problem_on_its_own_line() {
        let error = ConfigError::Invalid {
            problems: vec!["a is wrong".into(), "b is wrong".into()],
        };
        assert_eq!(
            error.to_string(),
            "standin configuration has 2 problem(s):\n  - a is wrong\n  - b is wrong"
        );
    }
}
