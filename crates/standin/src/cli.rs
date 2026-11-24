//! Command line: `standin <subcommand>`.

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::config::Paths;
use crate::model::{EventStatus, PauseReason, ProposalStatus, Usage};
use crate::store::SqliteStore;
use crate::traits::{Clock, Store, SystemClock};

/// Connects the Slack and GitLab messages addressed to you with Claude Code on your own machine.
#[derive(Debug, Parser)]
#[command(name = "standin", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Run the daemon in the foreground.
    Daemon,
    /// Run the read-only MCP bridge for a research lane run. Started by Claude, not by people.
    #[command(name = "mcp-read")]
    McpRead,
    /// Check the setup: config, secrets, Slack scopes, GitLab token, the claude CLI, and power.
    Doctor,
    /// Show queue, running work, pending cards, and today's usage.
    Status {
        /// Print JSON, for the menu bar app and scripts.
        #[arg(long)]
        json: bool,
    },
    /// Stop all new runs and actions.
    Pause,
    /// Undo `pause`.
    Resume,
    /// Register the daemon as a login item and write a config template.
    Install,
    /// Remove the login item. Leaves config and state in place.
    Uninstall,
}

/// Sets up logs on stderr. `STANDIN_LOG` takes a filter such as "debug" or "standin=debug".
pub fn init_logging(command: &Command) {
    use tracing_subscriber::EnvFilter;
    // mcp-read speaks the protocol on stdout and is started by Claude, so it logs only problems.
    let default = match command {
        Command::McpRead => "warn",
        _ => "info",
    };
    let filter = EnvFilter::try_from_env("STANDIN_LOG").unwrap_or_else(|_| EnvFilter::new(default));
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .try_init();
}

/// Runs one subcommand.
pub async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::McpRead => crate::bridge::client::run().await,
        Command::Daemon => crate::daemon::run(Paths::from_process_env()?).await,
        Command::Doctor => {
            let paths = Paths::from_process_env()?;
            let checks = crate::doctor::run(&paths).await;
            for check in &checks {
                println!("{}", check.line());
            }
            if checks.iter().any(|c| c.level == crate::doctor::Level::Fail) {
                anyhow::bail!("some checks failed");
            }
            Ok(())
        }
        Command::Status { json } => {
            let paths = Paths::from_process_env()?;
            let status = read_status(&paths, SystemClock.now())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("{}", status.text());
            }
            Ok(())
        }
        Command::Pause => {
            set_paused(&Paths::from_process_env()?, true)?;
            println!("Paused. Nothing new runs and nothing goes out. `standin resume` undoes it.");
            Ok(())
        }
        Command::Resume => {
            let paths = Paths::from_process_env()?;
            set_paused(&paths, false)?;
            if paths.pause_file.exists() {
                println!(
                    "Resumed, but {} still exists. Remove it to let work start.",
                    paths.pause_file.display()
                );
            } else {
                println!("Resumed.");
            }
            Ok(())
        }
        Command::Install => {
            for line in crate::service::install(&Paths::from_process_env()?)? {
                println!("{line}");
            }
            Ok(())
        }
        Command::Uninstall => {
            for line in crate::service::uninstall()? {
                println!("{line}");
            }
            Ok(())
        }
    }
}

/// Writes the owner pause switch into the database the daemon reads.
fn set_paused(paths: &Paths, paused: bool) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let store = SqliteStore::open(&paths.db)?;
    store.set_cursor(crate::daemon::PAUSED_CURSOR, if paused { "1" } else { "0" })?;
    Ok(())
}

/// What `standin status` reports.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    pub version: &'static str,
    pub home: String,
    pub daemon_running: bool,
    pub paused: bool,
    pub pause_reasons: Vec<PauseReason>,
    /// Events waiting for their conversation to run.
    pub queued_events: u64,
    /// Events in a run right now.
    pub running_events: u64,
    /// Cards waiting for the owner's tap.
    pub pending_cards: u64,
    /// Runs and spend in the last 24 hours.
    pub usage_24h: Usage,
    pub caps: Option<Caps>,
    /// Why the config could not be read, when it could not.
    pub config_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Caps {
    pub runs_per_day: u32,
    pub daily_usd: f64,
}

impl Status {
    pub fn text(&self) -> String {
        let mut lines = vec![match (self.daemon_running, self.paused) {
            (false, _) => "standin is not running.".to_owned(),
            (true, false) => "standin is running.".to_owned(),
            (true, true) => "standin is running but paused.".to_owned(),
        }];
        for reason in &self.pause_reasons {
            lines.push(format!(
                "Paused: {}.",
                crate::daemon::describe_pause(reason)
            ));
        }
        lines.push(format!("Queued events: {}", self.queued_events));
        lines.push(format!("Events in a run: {}", self.running_events));
        lines.push(format!("Cards waiting for you: {}", self.pending_cards));
        let caps = match &self.caps {
            Some(caps) => format!(" of {} runs and ${:.2}", caps.runs_per_day, caps.daily_usd),
            None => String::new(),
        };
        lines.push(format!(
            "Last 24 hours: {} runs, ${:.2}{caps}.",
            self.usage_24h.runs, self.usage_24h.cost_usd
        ));
        if let Some(err) = &self.config_error {
            lines.push(format!("Config: {err}"));
        }
        lines.join("\n")
    }
}

/// Reads the status without starting anything. A missing database reads as empty, and is not
/// created.
pub fn read_status(paths: &Paths, now: crate::model::Timestamp) -> anyhow::Result<Status> {
    let (config, config_error) = match crate::config::load(paths) {
        Ok(config) => (Some(config), None),
        Err(err) => (None, Some(err.to_string())),
    };
    let mut status = Status {
        version: env!("CARGO_PKG_VERSION"),
        home: paths.home.display().to_string(),
        daemon_running: crate::daemon::daemon_running(&paths.state_dir),
        paused: paths.pause_file.exists(),
        pause_reasons: Vec::new(),
        queued_events: 0,
        running_events: 0,
        pending_cards: 0,
        usage_24h: Usage::default(),
        caps: config.as_ref().map(|c| Caps {
            runs_per_day: c.limits.runs_per_day,
            daily_usd: c.limits.daily_usd,
        }),
        config_error,
    };
    if paths.pause_file.exists() {
        status.pause_reasons.push(PauseReason::PauseFile);
    }
    if !paths.db.exists() {
        return Ok(status);
    }
    let store = SqliteStore::open(&paths.db)?;
    status.queued_events = store.count_events(EventStatus::New)?;
    status.running_events = store.count_events(EventStatus::Processing)?;
    status.pending_cards = store.proposals_with_status(ProposalStatus::Pending)?.len() as u64;
    status.usage_24h = store.usage_since(now - chrono::Duration::hours(24))?;
    status.pause_reasons = match &config {
        Some(config) => crate::daemon::pause_reasons(&store, paths, config, now),
        None => {
            let mut reasons = status.pause_reasons.clone();
            if store.cursor(crate::daemon::PAUSED_CURSOR)?.as_deref() == Some("1") {
                reasons.insert(0, PauseReason::Owner);
            }
            reasons
        }
    };
    status.paused = !status.pause_reasons.is_empty();
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommands_parse() {
        let cli = Cli::try_parse_from(["standin", "mcp-read"]).unwrap();
        assert_eq!(cli.command, Command::McpRead);
        let cli = Cli::try_parse_from(["standin", "doctor"]).unwrap();
        assert_eq!(cli.command, Command::Doctor);
        let cli = Cli::try_parse_from(["standin", "status", "--json"]).unwrap();
        assert_eq!(cli.command, Command::Status { json: true });
        assert!(Cli::try_parse_from(["standin", "nope"]).is_err());
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn status_reads_an_empty_home_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let status = read_status(&paths, chrono::Utc::now()).unwrap();
        assert!(!status.daemon_running);
        assert!(!status.paused);
        assert!(status.config_error.is_some());
        assert!(!paths.db.exists());
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["queued_events"], 0);
    }

    #[test]
    fn pause_and_resume_reach_the_status() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        set_paused(&paths, true).unwrap();
        let status = read_status(&paths, chrono::Utc::now()).unwrap();
        assert!(status.paused);
        assert_eq!(status.pause_reasons, vec![PauseReason::Owner]);
        set_paused(&paths, false).unwrap();
        assert!(!read_status(&paths, chrono::Utc::now()).unwrap().paused);
    }
}
