//! `standin doctor`: checks the setup without calling the model.
//!
//! It reads the config and the tokens, asks Slack and GitLab who the tokens belong to, checks the
//! user token's scopes, opens a Socket Mode connection and closes it (only when the daemon is not
//! running, since the daemon holds its own), and checks that the `claude` CLI is installed and
//! logged in. It never starts a model run and never posts anything.

use std::path::Path;
use std::time::Duration;

use crate::config::{Config, KeepAwake, Paths};
use crate::secrets::Secrets;
use crate::slack::web::{SlackTokens, SlackWeb, USER_READ_SCOPES};
use crate::traits::{GitlabApi, SlackApi, SlackIdentity};

/// A network check gives up after this long.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// How one check went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    /// Works, but the owner should know something.
    Warn,
    /// standin cannot work until this is fixed.
    Fail,
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub name: &'static str,
    pub detail: String,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Check {
        Check {
            level: Level::Ok,
            name,
            detail: detail.into(),
        }
    }

    fn warn(name: &'static str, detail: impl Into<String>) -> Check {
        Check {
            level: Level::Warn,
            name,
            detail: detail.into(),
        }
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Check {
        Check {
            level: Level::Fail,
            name,
            detail: detail.into(),
        }
    }

    /// The line printed for this check.
    pub fn line(&self) -> String {
        let tag = match self.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        format!("{tag} {}: {}", self.name, self.detail)
    }
}

/// Runs every check and returns the report.
pub async fn run(paths: &Paths) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(Check::ok(
        "home",
        format!("{} (set STANDIN_HOME to use another)", paths.home.display()),
    ));

    let config = match crate::config::load(paths) {
        Ok(config) => {
            checks.push(Check::ok(
                "config",
                format!("{} is valid", paths.config_file.display()),
            ));
            Some(config)
        }
        Err(err) => {
            checks.push(Check::fail("config", err.to_string()));
            None
        }
    };

    let secrets = match crate::secrets::load_default(&paths.env_file) {
        Ok(secrets) => {
            let gitlab = if secrets.gitlab.is_some() {
                "and a GitLab token"
            } else {
                "and no GitLab token"
            };
            checks.push(Check::ok(
                "tokens",
                format!("found the three Slack tokens {gitlab}"),
            ));
            Some(secrets)
        }
        Err(err) => {
            checks.push(Check::fail("tokens", err.to_string()));
            None
        }
    };

    if let (Some(config), Some(secrets)) = (&config, &secrets) {
        let daemon_running = crate::daemon::daemon_running(&paths.state_dir);
        checks.extend(slack_checks(config, secrets, daemon_running).await);
        checks.extend(gitlab_checks(config, secrets).await);
    }

    let claude_bin = claude_bin(config.as_ref().and_then(|c| c.claude_bin.as_deref()));
    checks.extend(claude_checks(&claude_bin, &paths.home).await);
    checks.push(usage_warning());
    if let Some(config) = &config {
        checks.push(power_check(config.power.keep_awake));
    }
    checks.extend(state_checks(paths));
    checks
}

async fn timed<T, E: std::fmt::Display>(
    work: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(CHECK_TIMEOUT, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "no answer within {} seconds",
            CHECK_TIMEOUT.as_secs()
        )),
    }
}

/// `daemon_running` skips opening the websocket. Slack spreads envelopes over every open
/// connection of the app and never redelivers an unacknowledged card tap, so a second connection
/// next to the daemon's could swallow one.
async fn slack_checks(config: &Config, secrets: &Secrets, daemon_running: bool) -> Vec<Check> {
    let mut checks = Vec::new();
    let api = match SlackWeb::new(SlackTokens {
        bot: secrets.slack_bot.clone(),
        app: secrets.slack_app.clone(),
        user: secrets.slack_user.clone(),
    }) {
        Ok(api) => api,
        Err(err) => return vec![Check::fail("slack", err.to_string())],
    };

    match timed(api.auth_test(SlackIdentity::Owner)).await {
        Ok(auth)
            if auth.user_id == config.owner.slack_user_id
                && auth.team_id == config.owner.slack_team_id =>
        {
            checks.push(Check::ok(
                "slack user token",
                format!("belongs to you ({} in {})", auth.user_id, auth.team_id),
            ));
        }
        Ok(auth) => checks.push(Check::fail(
            "slack user token",
            format!(
                "belongs to {} in {}, but config.toml names {} in {}",
                auth.user_id, auth.team_id, config.owner.slack_user_id, config.owner.slack_team_id
            ),
        )),
        Err(err) => checks.push(Check::fail("slack user token", err)),
    }

    match timed(api.token_scopes(SlackIdentity::Owner)).await {
        Ok(scopes) => {
            let missing: Vec<&str> = USER_READ_SCOPES
                .iter()
                .chain(std::iter::once(&"chat:write"))
                .copied()
                .filter(|scope| !scopes.iter().any(|s| s == scope))
                .collect();
            if missing.is_empty() {
                checks.push(Check::ok(
                    "slack user scopes",
                    "all read scopes and chat:write",
                ));
            } else {
                checks.push(Check::fail(
                    "slack user scopes",
                    format!(
                        "missing {}; add them to the app's user token scopes and reinstall the app",
                        missing.join(", ")
                    ),
                ));
            }
        }
        Err(err) => checks.push(Check::fail("slack user scopes", err)),
    }

    match timed(api.auth_test(SlackIdentity::Bot)).await {
        Ok(auth) if auth.team_id == config.owner.slack_team_id => {
            checks.push(Check::ok(
                "slack bot token",
                format!("bot user {}", auth.user_id),
            ));
        }
        Ok(auth) => checks.push(Check::fail(
            "slack bot token",
            format!(
                "belongs to workspace {}, not {}",
                auth.team_id, config.owner.slack_team_id
            ),
        )),
        Err(err) => checks.push(Check::fail("slack bot token", err)),
    }

    checks.push(socket_check(timed(api.socket_url()).await, daemon_running).await);
    checks
}

async fn gitlab_checks(config: &Config, secrets: &Secrets) -> Vec<Check> {
    let Some(host) = &config.gitlab.host else {
        return vec![Check::ok("gitlab", "turned off in config.toml")];
    };
    let Some(token) = &secrets.gitlab else {
        return vec![Check::warn(
            "gitlab",
            format!("gitlab.host is {host} but no GitLab token was found, so GitLab stays off"),
        )];
    };
    let client = match crate::gitlab::client::GitlabClient::new(host, token.clone()) {
        Ok(client) => client,
        Err(err) => return vec![Check::fail("gitlab", err.to_string())],
    };
    match timed(client.me()).await {
        Ok(me) => match &config.owner.gitlab_username {
            Some(name) if *name != me.username => vec![Check::fail(
                "gitlab token",
                format!("belongs to {}, but config.toml names {name}", me.username),
            )],
            _ => vec![Check::ok(
                "gitlab token",
                format!("works on {host} as {}", me.username),
            )],
        },
        Err(err) => vec![Check::fail("gitlab token", err)],
    }
}

/// What to do when the daemon cannot find `claude`. The app's daemon gets a fixed PATH and no
/// shell environment, so the config key is the setting an app user can change.
pub const CLAUDE_BIN_ADVICE: &str = "install Claude Code, or set claude_bin in config.toml to the \
     path that `command -v claude` prints in Terminal";

/// Runs a short command with a timeout and returns its exit success and stdout.
async fn short_command(bin: &Path, args: &[&str], cwd: &Path) -> Result<(bool, String), String> {
    let mut command = tokio::process::Command::new(bin);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(CHECK_TIMEOUT, command.output()).await {
        Ok(Ok(out)) => Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        )),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "no answer within {} seconds",
            CHECK_TIMEOUT.as_secs()
        )),
    }
}

/// The `claude` binary the daemon would start, given `claude_bin` from config.toml.
pub fn claude_bin(config_bin: Option<&Path>) -> std::path::PathBuf {
    crate::harness::claude::resolve_bin(
        std::env::var_os(crate::harness::claude::BIN_ENV),
        config_bin,
    )
}

/// Opens the Socket Mode websocket at `socket_url` and closes it again, unless `daemon_running`.
async fn socket_check(socket_url: Result<url::Url, String>, daemon_running: bool) -> Check {
    match socket_url {
        Ok(_) if daemon_running => socket_check_skipped(),
        Ok(url) => {
            let connect = tokio_tungstenite::connect_async(url.as_str());
            match tokio::time::timeout(CHECK_TIMEOUT, connect).await {
                Ok(Ok((mut ws, _))) => {
                    let _ = ws.close(None).await;
                    Check::ok("slack socket mode", "connected and closed again")
                }
                Ok(Err(err)) => Check::fail(
                    "slack socket mode",
                    format!("the websocket did not open: {err}"),
                ),
                Err(_) => Check::fail("slack socket mode", "the websocket did not open in time"),
            }
        }
        Err(err) => Check::fail(
            "slack socket mode",
            format!(
                "apps.connections.open failed: {err}; is Socket Mode on, with an app token that has connections:write?"
            ),
        ),
    }
}

/// The socket line when the daemon already holds the Socket Mode connection.
fn socket_check_skipped() -> Check {
    Check::ok(
        "slack socket mode",
        "the app token can open a connection; the websocket itself was not opened because the \
         running daemon already holds one",
    )
}

async fn claude_checks(bin: &Path, cwd: &Path) -> Vec<Check> {
    let cwd = if cwd.is_dir() { cwd } else { Path::new("/") };
    let mut checks = Vec::new();
    match short_command(bin, &["--version"], cwd).await {
        Ok((true, version)) => checks.push(Check::ok("claude cli", version)),
        Ok((false, _)) => {
            checks.push(Check::fail("claude cli", "`claude --version` failed"));
            return checks;
        }
        Err(err) => {
            checks.push(Check::fail(
                "claude cli",
                format!(
                    "could not run {}: {err}; {}",
                    bin.display(),
                    CLAUDE_BIN_ADVICE
                ),
            ));
            return checks;
        }
    }
    // `claude auth status` reads the local login and makes no model call.
    match short_command(bin, &["auth", "status", "--json"], cwd).await {
        Ok((ok, out)) => checks.push(login_check(ok, &out)),
        Err(err) => checks.push(Check::warn(
            "claude login",
            format!("could not check: {err}"),
        )),
    }
    checks
}

/// Reads `claude auth status --json`. Only whether a login exists is used; no account detail is
/// printed.
pub fn login_check(exit_ok: bool, out: &str) -> Check {
    let value: Option<serde_json::Value> = serde_json::from_str(out).ok();
    let flag = value.as_ref().and_then(|v| {
        ["loggedIn", "logged_in", "authenticated"]
            .iter()
            .find_map(|k| v.get(*k).and_then(serde_json::Value::as_bool))
    });
    match (exit_ok, flag) {
        (_, Some(true)) | (true, None) => Check::ok("claude login", "logged in"),
        (_, Some(false)) | (false, None) => Check::fail(
            "claude login",
            "not logged in; run `claude` once and sign in with your subscription",
        ),
    }
}

fn usage_warning() -> Check {
    Check::warn(
        "claude usage",
        "standin's caps count only its own runs and cannot see your interactive Claude use. If extra usage is turned on for your Claude account, work past your plan's limits is billed. Check it in your Claude account settings.",
    )
}

/// The keep-awake setting and what it can and cannot do.
pub fn power_check(setting: KeepAwake) -> Check {
    let lid = "A closed lid still sleeps the Mac unless it runs in clamshell mode with power and an external display; standin cannot change that. A locked screen is fine.";
    match setting {
        KeepAwake::Never => Check::warn(
            "power",
            format!(
                "keep_awake is \"never\", so the Mac may idle into sleep and miss messages until it wakes. {lid}"
            ),
        ),
        KeepAwake::Always => Check::ok(
            "power",
            format!(
                "keep_awake is \"always\": the Mac does not idle into sleep, even on battery. {lid}"
            ),
        ),
        KeepAwake::OnPower => {
            let now = match crate::power::on_ac_power() {
                Ok(true) => "on power now, so it stays awake",
                Ok(false) => "on battery now, so it may sleep",
                Err(_) => "the power source could not be read",
            };
            Check::ok(
                "power",
                format!(
                    "keep_awake is \"on_power\": the Mac stays awake while plugged in ({now}). {lid}"
                ),
            )
        }
    }
}

fn state_checks(paths: &Paths) -> Vec<Check> {
    let mut checks = Vec::new();
    if paths.pause_file.exists() {
        checks.push(Check::warn(
            "pause",
            format!(
                "{} exists, so no work starts until it is removed",
                paths.pause_file.display()
            ),
        ));
    }
    if crate::daemon::daemon_running(&paths.state_dir) {
        checks.push(Check::ok("daemon", "running"));
    } else {
        checks.push(Check::warn(
            "daemon",
            "not running; turn on Start at Login in the Standin menu, or without the app run \
             `standin daemon` or `standin install`",
        ));
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_reads_the_json_flag_or_the_exit_code() {
        assert_eq!(login_check(true, r#"{"loggedIn":true}"#).level, Level::Ok);
        assert_eq!(
            login_check(true, r#"{"loggedIn":false}"#).level,
            Level::Fail
        );
        assert_eq!(login_check(true, "not json").level, Level::Ok);
        assert_eq!(login_check(false, "").level, Level::Fail);
    }

    #[test]
    fn power_explains_the_lid() {
        for setting in [KeepAwake::Never, KeepAwake::Always, KeepAwake::OnPower] {
            assert!(power_check(setting).detail.contains("closed lid"));
        }
        assert_eq!(power_check(KeepAwake::Never).level, Level::Warn);
    }

    #[test]
    fn a_running_daemon_keeps_the_only_socket_mode_connection() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url =
                url::Url::parse(&format!("ws://{}/link", listener.local_addr().unwrap())).unwrap();

            let check = socket_check(Ok(url.clone()), true).await;
            assert_eq!(check.level, Level::Ok);
            assert!(check.detail.contains("running daemon"), "{}", check.detail);
            let accepted =
                tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
            assert!(accepted.is_err(), "doctor connected next to the daemon");

            // Without a daemon, doctor does try the websocket.
            let (check, accepted) = tokio::join!(
                socket_check(Ok(url), false),
                tokio::time::timeout(Duration::from_secs(5), async {
                    let (socket, _) = listener.accept().await.unwrap();
                    drop(socket);
                })
            );
            assert!(accepted.is_ok());
            assert_eq!(check.level, Level::Fail);
        });
    }

    #[test]
    fn lines_carry_their_level() {
        assert!(Check::fail("x", "y").line().starts_with("FAIL x: y"));
        assert!(Check::ok("x", "y").line().starts_with("ok"));
    }
}
