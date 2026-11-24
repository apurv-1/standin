//! The daemon: wires every module together and runs the loops.
//!
//! What it does, from docs/design.md:
//! - loads config, secrets and paths, takes the instance lock, opens the store and recovers work
//!   a crash interrupted;
//! - checks who the tokens belong to and probes the harness for the connector allowlist;
//! - keeps the Slack socket, the bridge server, the Slack sweep timer and the GitLab poll timer;
//! - turns Slack messages into events: owner DMs start at once, everything else waits for
//!   `BURST_QUIET` of silence in its conversation, which the store's due time handles;
//! - runs up to `limits.parallel_runs` handlers at once, owner lane first (the store's order);
//! - stores proposals, executes `auto` ones, draws one card per conversation for `ask` ones, and
//!   tells the owner what policy refused;
//! - handles taps, Edit and Answer modals, replies typed in a card's thread, and DM commands;
//! - honors every pause source: `pause` in the DM or the CLI, the `PAUSE` file, and the daily caps;
//! - holds the power assertion per `power.keep_awake`;
//! - stops on SIGTERM and SIGINT, which drops running handlers and so kills their claude children.
//!
//! Everything runs on one thread. Long work (runs, executions, polls) is spawned with
//! `spawn_local`, so the event loop keeps reading the socket while it happens.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{Notify, mpsc, watch};

use crate::bridge::server::DaemonReadTable;
use crate::config::{Config, Paths};
use crate::executor::{Executor, describe_target};
use crate::gitlab::intake::GitlabIntakeContext;
use crate::handlers::{self, HandlerDeps, HandlerError};
use crate::harness::tools::{ConnectorAllowlist, build_allowlist};
use crate::model::*;
use crate::policy::Policy;
use crate::slack::SlackNotifier;
use crate::slack::intake::{self, Classified, Incoming, IntakeContext};
use crate::slack::socket::SocketEvent;
use crate::store::INTERRUPTED;
use crate::traits::{
    Clock, GitlabApi, Harness, HarnessError, Notifier, ReadTable, Repos, SlackApi, SlackIdentity,
    Store,
};

/// Cursor that holds the owner's pause switch: "1" paused, anything else running. The CLI writes
/// it through the same database, which is how `standin pause` reaches a running daemon.
pub const PAUSED_CURSOR: &str = "owner_paused";
/// Cursor that remembers when the owner was last told about a daily cap, so it is said once.
const CAP_NOTICE_CURSOR: &str = "cap_notice_at";
/// Name of the lock file in the state directory. One daemon per state directory.
pub const LOCK_FILE: &str = "daemon.lock";

/// How often the scheduler looks for due work when nothing woke it.
const SCHEDULE_TICK: Duration = Duration::from_secs(5);
/// How often cards expire, the `PAUSE` file is read and power is checked.
const MAINTENANCE_TICK: Duration = Duration::from_secs(60);
/// A run that failed for a reason that may pass is tried this many times in total.
const MAX_TRIES: u32 = 2;
/// Wait before a transient failure is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(120);
/// Run and worktree directories untouched for this long are removed.
const STALE_DIR_AFTER: Duration = Duration::from_secs(48 * 60 * 60);
/// The daily caps look back this far.
const CAP_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
/// Shutdown waits this long for running work to stop before it gives up on it.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
/// Error text in owner messages is cut to this many characters.
const MAX_ERROR_CHARS: usize = 500;
/// How many audit rows `log` shows.
const LOG_ROWS: usize = 10;

/// Who is who, verified at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub owner_user_id: String,
    pub owner_team_id: String,
    /// The owner's DM channel with the bot.
    pub owner_dm_channel: String,
    pub bot_user_id: String,
    /// `None` when GitLab is off.
    pub gitlab_username: Option<String>,
}

/// Everything the daemon is built from. Production builds it in `run`; tests pass fakes.
pub struct Parts {
    pub config: Rc<Config>,
    pub paths: Rc<Paths>,
    pub store: Rc<dyn Store>,
    pub slack: Rc<dyn SlackApi>,
    pub gitlab: Option<Rc<dyn GitlabApi>>,
    pub harness: Rc<dyn Harness>,
    pub repos: Rc<dyn Repos>,
    pub clock: Rc<dyn Clock>,
    /// This binary, for the MCP config that starts `standin mcp-read`.
    pub exe: PathBuf,
    pub identity: Identity,
    /// Claude's transcript folders, so cleanup can remove those of deleted run directories.
    /// `None` when it cannot be found.
    pub claude_projects: Option<PathBuf>,
}

/// The running daemon.
pub struct Daemon {
    config: Rc<Config>,
    paths: Rc<Paths>,
    store: Rc<dyn Store>,
    slack: Rc<dyn SlackApi>,
    gitlab: Option<Rc<dyn GitlabApi>>,
    clock: Rc<dyn Clock>,
    reads: Rc<dyn ReadTable>,
    repos: Rc<dyn Repos>,
    notifier: Rc<dyn Notifier>,
    executor: Executor,
    deps: HandlerDeps,
    identity: Identity,
    intake: IntakeContext,
    claude_projects: Option<PathBuf>,
    /// Wakes the scheduler when work may have become due.
    wake: Notify,
    /// Runs and follow-ups in progress.
    running: Cell<u32>,
    /// Follow-ups waiting for a free run slot. The scheduler leaves the next free slots to them.
    follow_ups_waiting: Cell<u32>,
    /// Wakes follow-ups waiting for a slot when a run or follow-up ends.
    slot_freed: Notify,
    /// Conversations with a run or follow-up in progress, so two never share a session.
    busy: RefCell<HashSet<ConversationKey>>,
    /// Background work, awaited on shutdown.
    tasks: RefCell<Vec<tokio::task::JoinHandle<()>>>,
    sweeping: Cell<bool>,
    polling: Cell<bool>,
    shutdown: watch::Receiver<bool>,
}

// ---------------------------------------------------------------------------------------------
// Production entry
// ---------------------------------------------------------------------------------------------

/// Runs the daemon until a stop signal.
pub async fn run(paths: Paths) -> anyhow::Result<()> {
    // The stop signals are caught before anything slow. Startup can take many seconds, and the
    // default action for SIGTERM kills the process, which launchd counts as a crash and restarts.
    // Quitting the menu bar app right after opening it, or right after login, sends exactly that.
    let stop_signals = stop_signals();
    let (stop_tx, stop_rx) = watch::channel(false);
    let signals = tokio::task::spawn_local(async move {
        wait_for_stop_signal(stop_signals).await;
        tracing::info!("standin stopping");
        let _ = stop_tx.send(true);
    });

    paths
        .ensure_dirs()
        .with_context(|| format!("could not create {}", paths.state_dir.display()))?;
    let _lock = acquire_lock(&paths.state_dir.join(LOCK_FILE))?;
    let config = crate::config::load(&paths)?;
    let secrets = crate::secrets::load_default(&paths.env_file)?;
    let store = crate::store::SqliteStore::open(&paths.db)
        .with_context(|| format!("could not open {}", paths.db.display()))?;

    let slack = Rc::new(crate::slack::web::SlackWeb::new(
        crate::slack::web::SlackTokens {
            bot: secrets.slack_bot.clone(),
            app: secrets.slack_app.clone(),
            user: secrets.slack_user.clone(),
        },
    )?);
    let gitlab: Option<Rc<dyn GitlabApi>> = match (&config.gitlab.host, &secrets.gitlab) {
        (Some(host), Some(token)) => Some(Rc::new(crate::gitlab::client::GitlabClient::new(
            host,
            token.clone(),
        )?)),
        (Some(_), None) => {
            tracing::warn!("gitlab.host is set but no GitLab token was found; GitLab is off");
            None
        }
        _ => None,
    };
    let Some(identity) = unless_stopped(
        &stop_rx,
        verify_identity(&config, slack.as_ref(), gitlab.as_deref()),
    )
    .await
    else {
        tracing::info!("standin stopped while starting");
        return Ok(());
    };
    let identity = identity?;
    let repos = Rc::new(crate::repos::GitRepos::new(
        paths.repos_dir.clone(),
        paths.worktrees_dir.clone(),
        config.git.signing_key.clone(),
    ));
    let parts = Parts {
        paths: Rc::new(paths),
        store: Rc::new(store),
        slack: slack.clone(),
        gitlab,
        harness: Rc::new(crate::harness::claude::ClaudeHarness::from_env(
            config.claude_bin.as_deref(),
        )),
        config: Rc::new(config),
        repos,
        clock: Rc::new(crate::traits::SystemClock),
        exe: std::env::current_exe().context("could not find the standin binary")?,
        identity,
        claude_projects: crate::harness::claude::projects_dir(&|name| {
            std::env::var(name).ok().filter(|value| !value.is_empty())
        }),
    };

    let Some(daemon) = unless_stopped(&stop_rx, Daemon::start(parts, stop_rx.clone())).await else {
        tracing::info!("standin stopped while starting");
        return Ok(());
    };
    let daemon = daemon?;

    let (events_tx, events_rx) = mpsc::channel(256);
    let socket_api = slack.clone();
    let socket_stop = stop_rx.clone();
    let socket = tokio::task::spawn_local(async move {
        if let Err(err) =
            crate::slack::socket::run(socket_api.as_ref(), events_tx, socket_stop).await
        {
            tracing::error!(error = %err, "the Slack socket stopped for good");
        }
    });
    let power_setting = daemon.config.power.keep_awake;
    let power = tokio::task::spawn_local(crate::power::hold_while_running(
        power_setting,
        stop_rx.clone(),
    ));

    let result = daemon.serve(events_rx).await;
    signals.abort();
    let _ = socket.await;
    let _ = power.await;
    tracing::info!("standin stopped");
    result
}

/// Handlers for SIGTERM and SIGINT. From here on those signals no longer kill the process.
/// `None` when they could not be installed.
fn stop_signals() -> Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)> {
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(term), Ok(int)) => Some((term, int)),
        _ => None,
    }
}

/// Waits for SIGTERM or SIGINT.
async fn wait_for_stop_signal(
    signals: Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>,
) {
    let Some((mut term, mut int)) = signals else {
        // Without signal handlers the daemon can still be stopped by a kill; it just will not
        // clean up first.
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Runs `work` unless a stop comes first. `None` means the stop came first, and `work` is
/// dropped, which also ends any child process it started.
async fn unless_stopped<T>(
    stop: &watch::Receiver<bool>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let mut stop = stop.clone();
    let stopped = async move {
        if stop.wait_for(|stopped| *stopped).await.is_err() {
            // The sender is gone without a stop, so none will come.
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        () = stopped => None,
        out = work => Some(out),
    }
}

/// How long a starting daemon keeps trying for the lock. A `daemon_running` probe holds a shared
/// lock for a moment, and must never make a starting daemon give up.
const LOCK_WAIT: Duration = Duration::from_secs(1);

/// Takes an exclusive lock on `path` for the life of the returned file. The OS drops the lock
/// when the process dies, so a crash leaves nothing stale. It keeps trying for `LOCK_WAIT`, so a
/// status probe that holds the lock for an instant does not look like a second daemon.
pub fn acquire_lock(path: &Path) -> anyhow::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another standin daemon is already running on {}",
                path.parent().unwrap_or(path).display()
            ),
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("could not lock {}", path.display()));
            }
        }
    }
}

/// True when a daemon holds the lock in this state directory.
///
/// It asks for a shared lock, never the exclusive one, so probes never block each other, and
/// `acquire_lock` waits out the instant a probe holds it.
pub fn daemon_running(state_dir: &Path) -> bool {
    let path = state_dir.join(LOCK_FILE);
    let Ok(file) = std::fs::File::open(&path) else {
        return false;
    };
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// Checks that the tokens belong to the configured owner, and learns the bot and DM ids.
pub async fn verify_identity(
    config: &Config,
    slack: &dyn SlackApi,
    gitlab: Option<&dyn GitlabApi>,
) -> anyhow::Result<Identity> {
    let owner = slack
        .auth_test(SlackIdentity::Owner)
        .await
        .context("the Slack user token does not work")?;
    if owner.user_id != config.owner.slack_user_id || owner.team_id != config.owner.slack_team_id {
        anyhow::bail!(
            "the Slack user token belongs to {} in {}, but config.toml names {} in {}",
            owner.user_id,
            owner.team_id,
            config.owner.slack_user_id,
            config.owner.slack_team_id
        );
    }
    let bot = slack
        .auth_test(SlackIdentity::Bot)
        .await
        .context("the Slack bot token does not work")?;
    if bot.team_id != owner.team_id {
        anyhow::bail!("the Slack bot and user tokens belong to different workspaces");
    }
    let dm = slack
        .open_dm(&owner.user_id)
        .await
        .context("could not open the DM between the bot and you")?;
    let gitlab_username = match gitlab {
        None => None,
        Some(api) => match &config.owner.gitlab_username {
            Some(name) => Some(name.clone()),
            None => Some(
                api.me()
                    .await
                    .context("the GitLab token does not work")?
                    .username,
            ),
        },
    };
    Ok(Identity {
        owner_user_id: owner.user_id,
        owner_team_id: owner.team_id,
        owner_dm_channel: dm,
        bot_user_id: bot.user_id,
        gitlab_username,
    })
}

// ---------------------------------------------------------------------------------------------
// Building and serving
// ---------------------------------------------------------------------------------------------

impl Daemon {
    /// Builds the daemon from its parts and probes the harness for the connector allowlist.
    /// No model call is made.
    pub async fn start(
        parts: Parts,
        shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Rc<Daemon>> {
        let policy = Policy::from_config(&parts.config.policy).map_err(|errors| {
            let lines: Vec<String> = errors
                .iter()
                .map(|e| format!("policy: {}", e.reason))
                .collect();
            anyhow::anyhow!(lines.join("\n"))
        })?;
        let probe_dir = parts.paths.runs_dir.join("probe");
        std::fs::create_dir_all(&probe_dir)?;
        let init = parts
            .harness
            .probe(&probe_dir)
            .await
            .context("could not start the claude CLI; run `standin doctor`")?;
        let allowlist = build_allowlist(&init);
        tracing::info!(
            allowed = allowlist.allowed.len(),
            denied = allowlist.denied.len(),
            "read the connector tools from the claude CLI"
        );
        Ok(Rc::new(Daemon::assemble(
            parts, policy, allowlist, shutdown,
        )))
    }

    fn assemble(
        parts: Parts,
        policy: Policy,
        allowlist: ConnectorAllowlist,
        shutdown: watch::Receiver<bool>,
    ) -> Daemon {
        let Parts {
            config,
            paths,
            store,
            slack,
            gitlab,
            harness,
            repos,
            clock,
            exe,
            identity,
            claude_projects,
        } = parts;
        let reads: Rc<dyn ReadTable> = Rc::new(DaemonReadTable::new(
            slack.clone(),
            gitlab.clone(),
            clock.clone(),
            config.gitlab.projects.clone(),
        ));
        let notifier: Rc<dyn Notifier> = Rc::new(SlackNotifier::new(
            slack.clone(),
            identity.owner_dm_channel.clone(),
        ));
        let executor = Executor {
            slack: slack.clone(),
            gitlab: gitlab.clone(),
            repos: repos.clone(),
            store: store.clone(),
            clock: clock.clone(),
        };
        let deps = HandlerDeps {
            config: config.clone(),
            paths: paths.clone(),
            store: store.clone(),
            slack: slack.clone(),
            gitlab: gitlab.clone(),
            harness: harness.clone(),
            reads: reads.clone(),
            repos: repos.clone(),
            clock: clock.clone(),
            policy: Rc::new(policy),
            allowlist: Rc::new(allowlist),
            exe,
        };
        let intake = IntakeContext {
            owner_user_id: identity.owner_user_id.clone(),
            owner_team_id: identity.owner_team_id.clone(),
            owner_dm_channel: identity.owner_dm_channel.clone(),
            bot_user_id: identity.bot_user_id.clone(),
            group_ids: config.slack.group_ids.clone(),
            trusted: config.trust.people.iter().cloned().collect(),
        };
        Daemon {
            config,
            paths,
            store,
            slack,
            gitlab,
            clock,
            reads,
            repos,
            notifier,
            executor,
            deps,
            identity,
            intake,
            claude_projects,
            wake: Notify::new(),
            running: Cell::new(0),
            follow_ups_waiting: Cell::new(0),
            slot_freed: Notify::new(),
            busy: RefCell::new(HashSet::new()),
            tasks: RefCell::new(Vec::new()),
            sweeping: Cell::new(false),
            polling: Cell::new(false),
            shutdown,
        }
    }

    /// Serves until the shutdown signal: recovers, then runs the event loop and the timers.
    pub async fn serve(
        self: &Rc<Self>,
        mut events: mpsc::Receiver<SocketEvent>,
    ) -> anyhow::Result<()> {
        self.recover().await;

        let listener =
            crate::bridge::server::bind(&self.paths.bridge_socket).with_context(|| {
                format!(
                    "could not open the bridge socket {}",
                    self.paths.bridge_socket.display()
                )
            })?;
        let bridge = tokio::task::spawn_local(crate::bridge::server::serve(
            listener,
            self.reads.clone(),
            self.shutdown.clone(),
        ));

        let mut shutdown = self.shutdown.clone();
        let mut sweep = interval(minutes(self.config.poll.slack_sweep_minutes));
        let mut gitlab = interval(minutes(self.config.poll.gitlab_minutes));
        let mut maintenance = interval(MAINTENANCE_TICK);
        let mut schedule = interval(SCHEDULE_TICK);
        let mut socket_open = true;
        tracing::info!(paused = ?self.pause_reasons(), "standin started");
        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                _ = shutdown.changed() => {}
                event = events.recv(), if socket_open => match event {
                    Some(event) => self.on_socket_event(event).await,
                    // The socket task ended for good. Polls and the sweep still bring work in.
                    None => {
                        tracing::warn!("no more Slack socket events; relying on the sweep");
                        socket_open = false;
                    }
                },
                _ = sweep.tick() => self.spawn_sweep(),
                _ = gitlab.tick() => self.spawn_gitlab_poll(),
                _ = maintenance.tick() => self.maintain().await,
                _ = schedule.tick() => self.schedule(),
                _ = self.wake.notified() => self.schedule(),
            }
        }

        // Dropping a run's future kills its claude child. Each task watches the same signal.
        let tasks: Vec<_> = self.tasks.borrow_mut().drain(..).collect();
        let wait_all = futures_util::future::join_all(tasks);
        if tokio::time::timeout(SHUTDOWN_GRACE, wait_all)
            .await
            .is_err()
        {
            tracing::warn!(
                "some work did not stop in time; its events are retried at the next start"
            );
        }
        let _ = bridge.await;
        let _ = std::fs::remove_file(&self.paths.bridge_socket);
        Ok(())
    }

    fn spawn(self: &Rc<Self>, work: impl std::future::Future<Output = ()> + 'static) {
        let handle = tokio::task::spawn_local(work);
        let mut tasks = self.tasks.borrow_mut();
        tasks.retain(|t| !t.is_finished());
        tasks.push(handle);
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn stopping(&self) -> bool {
        *self.shutdown.borrow()
    }
}

fn interval(every: Duration) -> tokio::time::Interval {
    let mut timer = tokio::time::interval(every);
    // After a sleep of the Mac, one tick is enough; a burst of missed ticks would be waste.
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

fn minutes(n: u32) -> Duration {
    Duration::from_secs(u64::from(n.max(1)) * 60)
}

fn after(at: Timestamp, wait: Duration) -> Timestamp {
    at + chrono::Duration::from_std(wait).unwrap_or(chrono::Duration::zero())
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let kept: String = text.chars().take(max.saturating_sub(3)).collect();
        format!("{kept}...")
    }
}

// ---------------------------------------------------------------------------------------------
// Pause and caps
// ---------------------------------------------------------------------------------------------

impl Daemon {
    /// Every reason standin is paused right now. Empty means it runs.
    pub fn pause_reasons(&self) -> Vec<PauseReason> {
        pause_reasons(self.store.as_ref(), &self.paths, &self.config, self.now())
    }

    /// True when new runs must not start.
    fn runs_paused(&self) -> bool {
        !self.pause_reasons().is_empty()
    }

    /// True when actions must not go out. The daily caps limit model spend, not actions, so an
    /// owner's tap still works when only a cap was reached.
    fn actions_paused(&self) -> bool {
        self.pause_reasons()
            .iter()
            .any(|r| matches!(r, PauseReason::Owner | PauseReason::PauseFile))
    }

    async fn tell_once_about_caps(&self) {
        let reasons = self.pause_reasons();
        let Some(cap) = reasons.iter().find(|r| {
            matches!(
                r,
                PauseReason::DailyBudget { .. } | PauseReason::DailyRuns { .. }
            )
        }) else {
            return;
        };
        let now = self.now();
        let told = self
            .store
            .cursor(CAP_NOTICE_CURSOR)
            .ok()
            .flatten()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .map(|at| at.with_timezone(&chrono::Utc));
        if told.is_some_and(|at| now.signed_duration_since(at) < chrono::Duration::hours(24)) {
            return;
        }
        let _ = self.store.set_cursor(CAP_NOTICE_CURSOR, &now.to_rfc3339());
        let text = format!(
            "Paused: {}. Nothing new runs until the last 24 hours fall below the cap. Raise it in config.toml and restart to go on sooner.",
            describe_pause(cap)
        );
        self.tell(&text).await;
    }
}

/// Every reason standin is paused, from the store, the `PAUSE` file and the caps. The CLI uses it
/// too, so `standin status` and the daemon agree.
pub fn pause_reasons(
    store: &dyn Store,
    paths: &Paths,
    config: &Config,
    now: Timestamp,
) -> Vec<PauseReason> {
    let mut reasons = Vec::new();
    if store.cursor(PAUSED_CURSOR).ok().flatten().as_deref() == Some("1") {
        reasons.push(PauseReason::Owner);
    }
    if paths.pause_file.exists() {
        reasons.push(PauseReason::PauseFile);
    }
    let since = now - chrono::Duration::from_std(CAP_WINDOW).unwrap_or(chrono::Duration::zero());
    if let Ok(usage) = store.usage_since(since) {
        if usage.cost_usd >= config.limits.daily_usd {
            reasons.push(PauseReason::DailyBudget {
                spent_usd: usage.cost_usd,
                cap_usd: config.limits.daily_usd,
            });
        }
        if usage.runs >= config.limits.runs_per_day {
            reasons.push(PauseReason::DailyRuns {
                runs: usage.runs,
                cap: config.limits.runs_per_day,
            });
        }
    }
    reasons
}

/// One pause reason in words.
pub fn describe_pause(reason: &PauseReason) -> String {
    match reason {
        PauseReason::Owner => "you paused it".into(),
        PauseReason::PauseFile => "a PAUSE file exists in the state directory".into(),
        PauseReason::DailyBudget { spent_usd, cap_usd } => format!(
            "the daily budget is used up (${spent_usd:.2} of ${cap_usd:.2} in the last 24 hours)"
        ),
        PauseReason::DailyRuns { runs, cap } => {
            format!("the daily run cap is reached ({runs} of {cap} runs in the last 24 hours)")
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Recovery and maintenance
// ---------------------------------------------------------------------------------------------

impl Daemon {
    async fn recover(self: &Rc<Self>) {
        let now = self.now();
        let interrupted = self
            .store
            .interrupted_with_proposals()
            .unwrap_or_else(|err| {
                tracing::error!(error = %err, "could not list interrupted work");
                Vec::new()
            });
        match self.store.recover_interrupted(now) {
            Ok(0) => {}
            Ok(n) => tracing::info!(conversations = n, "requeued work a restart interrupted"),
            Err(err) => tracing::error!(error = %err, "could not recover interrupted work"),
        }
        for key in interrupted {
            let text = format!(
                "Could not finish the work on {}: {INTERRUPTED}. Some of its actions may not have run. Send it again if it still matters.",
                describe_conversation(&key)
            );
            self.tell(&text).await;
        }
        // An approved proposal may already have gone out before the crash. Running it again is
        // not safe, so it fails and the owner looks.
        for proposal in self
            .store
            .proposals_with_status(ProposalStatus::Approved)
            .unwrap_or_default()
        {
            if self
                .store
                .transition_proposal(
                    proposal.id,
                    ProposalStatus::Approved,
                    ProposalStatus::Failed,
                    Some(INTERRUPTED),
                )
                .unwrap_or(false)
            {
                let _ = self.executor.discard(&proposal).await;
                self.redraw(&proposal.conversation).await;
            }
        }
        // A tap may have reached Slack but not the store. Drawing the cards again puts the buttons
        // back for whatever is still pending.
        let pending = self
            .store
            .proposals_with_status(ProposalStatus::Pending)
            .unwrap_or_default();
        let mut seen = HashSet::new();
        for proposal in &pending {
            if seen.insert(proposal.conversation.clone()) {
                self.redraw(&proposal.conversation).await;
            }
        }
        self.clean_up(&pending).await;
    }

    /// Removes what nothing needs any more: stale directories, Claude's transcripts of the
    /// directories that are gone, and stored history past `limits.retention_days`.
    async fn clean_up(&self, pending: &[Proposal]) {
        self.clean_dirs(pending).await;
        if let Some(projects) = &self.claude_projects {
            remove_orphan_transcripts(projects, &[&self.paths.runs_dir, &self.paths.worktrees_dir]);
        }
        let days = i64::from(self.config.limits.retention_days);
        match self
            .store
            .prune_before(self.now() - chrono::Duration::days(days))
        {
            Ok(0) => {}
            Ok(n) => tracing::info!(conversations = n, "deleted history past its retention"),
            Err(err) => tracing::warn!(error = %err, "could not delete old history"),
        }
    }

    /// Removes worktrees and run directories nothing needs: not a pending change, and untouched
    /// for `STALE_DIR_AFTER`. Every run marks its directory used when it starts, and a session
    /// retires after a day without a run, so a live session's directory is never this old.
    async fn clean_dirs(&self, pending: &[Proposal]) {
        let mut keep: Vec<PathBuf> = pending
            .iter()
            .filter_map(|p| p.prepared.as_ref().map(|c| c.worktree.clone()))
            .collect();
        keep.extend(recent_entries(&self.paths.worktrees_dir));
        if let Err(err) = self.repos.sweep(&keep).await {
            tracing::warn!(error = %err, "could not sweep old worktrees");
        }
        let recent: HashSet<PathBuf> = recent_entries(&self.paths.runs_dir).into_iter().collect();
        if let Ok(entries) = std::fs::read_dir(&self.paths.runs_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !recent.contains(&path) && path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }
    }

    async fn maintain(self: &Rc<Self>) {
        let now = self.now();
        match self.store.expire_proposals(now) {
            Ok(expired) => {
                let mut seen = HashSet::new();
                for proposal in &expired {
                    let _ = self.executor.discard(proposal).await;
                    if seen.insert(proposal.conversation.clone()) {
                        self.redraw(&proposal.conversation).await;
                    }
                }
            }
            Err(err) => tracing::error!(error = %err, "could not expire cards"),
        }
        self.tell_once_about_caps().await;
        // Hourly is enough for directory cleanup; minute zero of the clock picks the hour.
        if now.timestamp() % 3600 < MAINTENANCE_TICK.as_secs() as i64 {
            let pending = self
                .store
                .proposals_with_status(ProposalStatus::Pending)
                .unwrap_or_default();
            self.clean_up(&pending).await;
        }
        self.wake.notify_one();
    }
}

/// Removes the folders in Claude's `projects` directory that hold transcripts of a directory
/// under one of `parents` that no longer exists. A folder changed within `STALE_DIR_AFTER` is
/// kept, so a transcript whose name Claude shortened is never taken for an orphan while in use.
fn remove_orphan_transcripts(projects: &Path, parents: &[&Path]) {
    use crate::harness::claude::transcript_dir_name;
    let Ok(folders) = std::fs::read_dir(projects) else {
        return;
    };
    let prefixes: Vec<String> = parents
        .iter()
        .map(|parent| format!("{}-", transcript_dir_name(parent)))
        .collect();
    let live: Vec<String> = parents
        .iter()
        .filter_map(|parent| std::fs::read_dir(parent).ok())
        .flat_map(|entries| entries.flatten())
        .map(|entry| transcript_dir_name(&entry.path()))
        .collect();
    let recent: HashSet<PathBuf> = recent_entries(projects).into_iter().collect();
    for folder in folders.flatten() {
        let name = folder.file_name().to_string_lossy().into_owned();
        let path = folder.path();
        let ours = prefixes.iter().any(|prefix| name.starts_with(prefix));
        let in_use = live
            .iter()
            .any(|dir| name == *dir || name.starts_with(&format!("{dir}-")));
        if ours && !in_use && !recent.contains(&path) && !changed_recently(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// True when anything directly inside `dir` changed within `STALE_DIR_AFTER`. Claude appends to
/// a session's transcript file, which leaves the folder's own time alone.
fn changed_recently(dir: &Path) -> bool {
    !recent_entries(dir).is_empty()
}

/// Entries of `dir` modified within `STALE_DIR_AFTER`.
fn recent_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age < STALE_DIR_AFTER)
        })
        .map(|entry| entry.path())
        .collect()
}

/// A conversation in words, for messages to the owner.
pub fn describe_conversation(key: &ConversationKey) -> String {
    match key {
        ConversationKey::SlackThread { channel, thread_ts } => {
            format!("the Slack thread {thread_ts} in channel {channel}")
        }
        ConversationKey::OwnerDm { .. } => "your request in this DM".into(),
        ConversationKey::MergeRequest { project, iid } => format!("MR {project}!{iid}"),
        ConversationKey::Issue { project, iid } => format!("issue {project}#{iid}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Intake
// ---------------------------------------------------------------------------------------------

impl Daemon {
    async fn on_socket_event(self: &Rc<Self>, event: SocketEvent) {
        match event {
            SocketEvent::Connected { reconnect } => {
                if reconnect {
                    // Messages may have arrived while the socket was down.
                    self.spawn_sweep();
                }
            }
            SocketEvent::Disconnected { reason } => {
                tracing::debug!(%reason, "Slack socket dropped");
            }
            SocketEvent::Message {
                message,
                delivery,
                team_id,
            } => self.on_message(message, delivery, team_id).await,
            SocketEvent::Action(action) => {
                let daemon = self.clone();
                self.spawn(async move { daemon.on_action(action).await });
            }
            SocketEvent::Submission(submission) => {
                let daemon = self.clone();
                self.spawn(async move { daemon.on_submission(submission).await });
            }
        }
    }

    /// Classifies one delivered message and stores it as an event.
    pub async fn on_message(
        self: &Rc<Self>,
        message: SlackMessage,
        delivery: SlackDelivery,
        team_id: String,
    ) {
        // User events arrive for every message in every conversation the owner is in. Most are
        // not for standin, so they are dropped here, before any name lookup.
        if message.channel != self.identity.owner_dm_channel
            && intake::mention_target(
                &message.text,
                &self.identity.owner_user_id,
                &self.config.slack.group_ids,
            )
            .is_none()
        {
            return;
        }
        let incoming = Incoming {
            author: intake::resolve_author(self.slack.as_ref(), &message).await,
            channel_name: intake::resolve_channel_name(self.slack.as_ref(), &message.channel).await,
            message,
            delivery,
            team_id,
        };
        let now = self.now();
        let classified = match intake::classify(&incoming, &self.intake, self.store.as_ref(), now) {
            Ok(classified) => classified,
            Err(err) => {
                tracing::error!(error = %err, "could not classify a Slack message");
                return;
            }
        };
        match classified {
            Classified::Ignored(reason) => tracing::debug!(reason, "Slack message ignored"),
            Classified::TooLong { chars } => {
                let text = format!(
                    "That message is {chars} characters long, over the limit of {}. Send it shorter, or put the details in a file or a thread and link it.",
                    intake::MAX_INSTRUCTION_CHARS
                );
                self.tell(&text).await;
            }
            Classified::Event(event) => self.on_event(*event, &incoming.message).await,
        }
    }

    async fn on_event(self: &Rc<Self>, event: NewEvent, message: &SlackMessage) {
        let now = self.now();
        let dm = match &event.payload {
            EventPayload::OwnerDm(dm) => Some(dm.clone()),
            _ => None,
        };
        let Some(dm) = dm else {
            // A mention: work starts after the conversation has been quiet for a while.
            match self
                .store
                .insert_event(event, EventStatus::New, after(now, BURST_QUIET))
            {
                Ok(Some(stored)) => tracing::info!(event = %stored.key, "queued a mention"),
                Ok(None) => tracing::debug!("a mention seen before"),
                Err(err) => tracing::error!(error = %err, "could not store a mention"),
            }
            return;
        };

        // A reply typed in a card's thread is a follow-up on that card's conversation.
        let card_conversation = match &message.thread_ts {
            Some(root) if *root != message.ts => self.conversation_of_card(root),
            _ => None,
        };
        let instruction = dm.command.is_none() && card_conversation.is_none();
        if instruction {
            match self.store.insert_event(event, EventStatus::New, now) {
                Ok(Some(_)) => {
                    if self.runs_paused() {
                        let reasons: Vec<String> =
                            self.pause_reasons().iter().map(describe_pause).collect();
                        let text = format!(
                            "Queued, but standin is paused: {}. Send \"resume\" and I will start on it.",
                            reasons.join("; ")
                        );
                        self.tell(&text).await;
                    }
                    self.wake.notify_one();
                }
                Ok(None) => tracing::debug!("an owner DM seen before"),
                Err(err) => tracing::error!(error = %err, "could not store an owner DM"),
            }
            return;
        }

        // Commands and card replies are stored as skipped events, only so a second delivery of
        // the same message is not handled twice.
        match self.store.insert_event(event, EventStatus::Skipped, now) {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(err) => {
                tracing::error!(error = %err, "could not store an owner DM");
                return;
            }
        }
        match (dm.command.clone(), card_conversation) {
            (Some(OwnerCommand::Promote), card) => self.promote(&dm, card).await,
            (Some(command), _) => {
                let reply = self.command_reply(command);
                self.tell(&reply).await;
            }
            (None, Some(key)) => {
                let daemon = self.clone();
                let text = dm.text.clone();
                self.spawn(async move { daemon.follow_up(key, text).await });
            }
            (None, None) => {}
        }
    }

    /// The conversation whose card is the message at `ts` in the owner's DM.
    fn conversation_of_card(&self, ts: &str) -> Option<ConversationKey> {
        let mut keys: Vec<ConversationKey> = Vec::new();
        for status in [
            ProposalStatus::Pending,
            ProposalStatus::Executed,
            ProposalStatus::Failed,
            ProposalStatus::Rejected,
            ProposalStatus::Expired,
        ] {
            for p in self.store.proposals_with_status(status).unwrap_or_default() {
                if !keys.contains(&p.conversation) {
                    keys.push(p.conversation);
                }
            }
        }
        keys.into_iter().find(|key| {
            self.store
                .conversation(key)
                .ok()
                .flatten()
                .and_then(|c| c.card)
                .is_some_and(|card| card.ts == ts && card.channel == self.identity.owner_dm_channel)
        })
    }

    fn spawn_sweep(self: &Rc<Self>) {
        if self.sweeping.replace(true) {
            return;
        }
        let daemon = self.clone();
        self.spawn(async move {
            daemon.sweep().await;
            daemon.sweeping.set(false);
        });
    }

    /// The safety sweep over `search.messages`. The first one records what it finds as skipped,
    /// so standin never works through an old backlog.
    pub async fn sweep(self: &Rc<Self>) {
        let now = self.now();
        let first = match intake::is_first_sweep(self.store.as_ref()) {
            Ok(first) => first,
            Err(err) => {
                tracing::error!(error = %err, "could not read the sweep cursor");
                return;
            }
        };
        let found = match intake::sweep(
            self.slack.as_ref(),
            self.store.as_ref(),
            &self.intake,
            self.config.poll.slack_sweep_lookback_hours,
            now,
        )
        .await
        {
            Ok(found) => found,
            Err(err) => {
                tracing::warn!(error = %err, "Slack sweep failed");
                return;
            }
        };
        let status = if first {
            EventStatus::Skipped
        } else {
            EventStatus::New
        };
        let mut added = 0;
        for event in found.iter().cloned() {
            match self
                .store
                .insert_event(event, status, after(now, BURST_QUIET))
            {
                Ok(Some(_)) => added += 1,
                Ok(None) => {}
                Err(err) => tracing::error!(error = %err, "could not store a swept mention"),
            }
        }
        if let Err(err) = intake::mark_swept(self.store.as_ref(), now) {
            tracing::error!(error = %err, "could not move the sweep cursor");
        }
        if added > 0 {
            tracing::info!(added, first, "the Slack sweep found mentions");
            self.wake.notify_one();
        }
    }

    fn spawn_gitlab_poll(self: &Rc<Self>) {
        if self.gitlab.is_none() || self.polling.replace(true) {
            return;
        }
        let daemon = self.clone();
        self.spawn(async move {
            daemon.poll_gitlab().await;
            daemon.polling.set(false);
        });
    }

    /// One GitLab poll.
    pub async fn poll_gitlab(self: &Rc<Self>) {
        let Some(gitlab) = &self.gitlab else {
            return;
        };
        let ctx = GitlabIntakeContext {
            owner_username: self.identity.gitlab_username.clone().unwrap_or_default(),
            trusted: self.config.trust.people.iter().cloned().collect(),
            project_prefixes: self.config.gitlab.projects.clone(),
        };
        match crate::gitlab::intake::poll(gitlab.as_ref(), self.store.as_ref(), &ctx, self.now())
            .await
        {
            Ok(report) => {
                if report.inserted > 0 {
                    tracing::info!(new = report.inserted, "the GitLab poll found work");
                    self.wake.notify_one();
                }
            }
            Err(err) => tracing::warn!(error = %err, "GitLab poll failed"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Owner commands
// ---------------------------------------------------------------------------------------------

impl Daemon {
    fn command_reply(&self, command: OwnerCommand) -> String {
        match command {
            OwnerCommand::Pause => match self.store.set_cursor(PAUSED_CURSOR, "1") {
                Ok(()) => {
                    "Paused. Nothing new runs and nothing goes out. Send \"resume\" to continue."
                        .into()
                }
                Err(err) => format!("Could not pause: {err}"),
            },
            OwnerCommand::Resume => {
                if let Err(err) = self.store.set_cursor(PAUSED_CURSOR, "0") {
                    return format!("Could not resume: {err}");
                }
                self.wake.notify_one();
                let left: Vec<String> = self.pause_reasons().iter().map(describe_pause).collect();
                if left.is_empty() {
                    "Resumed.".into()
                } else {
                    format!(
                        "Resumed your pause, but standin is still paused: {}.",
                        left.join("; ")
                    )
                }
            }
            OwnerCommand::Status => self.status_text(),
            OwnerCommand::Budget => self.budget_text(),
            OwnerCommand::Log => self.log_text(),
            OwnerCommand::Promote => "Nothing to promote.".into(),
        }
    }

    fn status_text(&self) -> String {
        let reasons: Vec<String> = self.pause_reasons().iter().map(describe_pause).collect();
        let mut lines = vec![if reasons.is_empty() {
            "standin is running.".to_owned()
        } else {
            format!("standin is paused: {}.", reasons.join("; "))
        }];
        let queued = self.store.count_events(EventStatus::New).unwrap_or(0);
        let pending = self
            .store
            .proposals_with_status(ProposalStatus::Pending)
            .map(|p| p.len())
            .unwrap_or(0);
        lines.push(format!("Runs in progress: {}", self.running.get()));
        lines.push(format!("Queued events: {queued}"));
        lines.push(format!("Cards waiting for you: {pending}"));
        lines.push(self.usage_line());
        lines.join("\n")
    }

    fn usage_line(&self) -> String {
        let since = self.now() - chrono::Duration::from_std(CAP_WINDOW).unwrap_or_default();
        let usage = self.store.usage_since(since).unwrap_or_default();
        format!(
            "Last 24 hours: {} of {} runs, ${:.2} of ${:.2}.",
            usage.runs,
            self.config.limits.runs_per_day,
            usage.cost_usd,
            self.config.limits.daily_usd
        )
    }

    fn budget_text(&self) -> String {
        let limits = &self.config.limits;
        [
            self.usage_line(),
            format!(
                "Per run: ${:.2} in the owner lane, ${:.2} in the research lane. A session retires after ${:.2}.",
                limits.owner_run_usd, limits.research_run_usd, limits.session_usd
            ),
            "These caps cannot see your own interactive Claude use.".into(),
        ]
        .join("\n")
    }

    fn log_text(&self) -> String {
        let rows = self.store.recent_audit(LOG_ROWS).unwrap_or_default();
        if rows.is_empty() {
            return "Nothing has gone out yet.".into();
        }
        let mut lines = vec![format!("Last {} actions, newest first:", rows.len())];
        for row in rows {
            lines.push(format!(
                "{} {} to {}: {:?}. {}",
                row.at.format("%Y-%m-%d %H:%M UTC"),
                crate::slack::cards::action_label(row.action),
                row.target,
                row.outcome,
                cut(&row.detail, 200)
            ));
        }
        lines.join("\n")
    }

    /// "do it": the research lane work behind one card runs once more, in the owner lane.
    ///
    /// The target must be clear. A reply in a card's thread names that card's conversation. A
    /// top-level "do it" promotes only when exactly one research card is pending; with more than
    /// one, standin asks which one instead of guessing.
    async fn promote(self: &Rc<Self>, dm: &OwnerDm, card: Option<ConversationKey>) {
        let key = match card {
            Some(key) => key,
            None => {
                let mut pending = self
                    .store
                    .proposals_with_status(ProposalStatus::Pending)
                    .unwrap_or_default();
                pending.retain(|p| p.lane == Lane::Research);
                pending.sort_by_key(|p| p.id);
                let mut keys: Vec<ConversationKey> = Vec::new();
                for p in pending {
                    if !keys.contains(&p.conversation) {
                        keys.push(p.conversation);
                    }
                }
                match keys.len() {
                    0 => {
                        self.tell("There is no card from someone else's request to take over.")
                            .await;
                        return;
                    }
                    1 => keys.remove(0),
                    n => {
                        let names: Vec<String> = keys.iter().map(describe_conversation).collect();
                        self.tell(&format!(
                            "{n} cards are waiting: {}. Reply \"do it\" in the thread of the card you mean.",
                            names.join("; ")
                        ))
                        .await;
                        return;
                    }
                }
            }
        };
        let now = self.now();
        let event = NewEvent {
            key: EventKey(format!("promote:{}:{}", dm.channel, dm.ts)),
            conversation: key.clone(),
            trust: Trust::Owner,
            sender: Actor {
                id: self.identity.owner_user_id.clone(),
                name: String::new(),
                is_bot: false,
            },
            payload: EventPayload::Promote(OwnerDm {
                channel: dm.channel.clone(),
                ts: dm.ts.clone(),
                text: dm.text.clone(),
                command: None,
            }),
            occurred_at: now,
            received_at: now,
        };
        match self.store.promote(event, now) {
            Ok(Some(_)) => {
                self.tell(&format!(
                    "Taking over {} in the owner lane, for this one run.",
                    describe_conversation(&key)
                ))
                .await;
                self.wake.notify_one();
            }
            Ok(None) => {
                self.tell(&format!(
                    "Nothing to take over: {} is not waiting in the research lane.",
                    describe_conversation(&key)
                ))
                .await;
            }
            Err(err) => {
                tracing::error!(error = %err, "could not queue the promoted work");
                self.tell(&format!(
                    "Could not take over {}: {err}",
                    describe_conversation(&key)
                ))
                .await;
            }
        }
    }

    async fn tell(&self, text: &str) {
        if let Err(err) = self.notifier.tell(text, None).await {
            tracing::warn!(error = %err, "could not message the owner");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Scheduling and runs
// ---------------------------------------------------------------------------------------------

impl Daemon {
    /// Starts due work up to `limits.parallel_runs`. The store hands out owner lane work first.
    fn schedule(self: &Rc<Self>) {
        if self.stopping() || self.runs_paused() {
            return;
        }
        while self.running.get() + self.follow_ups_waiting.get()
            < self.config.limits.parallel_runs.max(1)
        {
            let now = self.now();
            let item = match self.store.claim_next(now) {
                Ok(Some(item)) => item,
                Ok(None) => return,
                Err(err) => {
                    tracing::error!(error = %err, "could not claim work");
                    return;
                }
            };
            let key = item.conversation.key.clone();
            if !self.busy.borrow_mut().insert(key.clone()) {
                // A follow-up on this conversation is running. Try again a little later. The events
                // never ran, so this does not use up their retry.
                let ids: Vec<RowId> = item.events.iter().map(|e| e.id).collect();
                let _ = self
                    .store
                    .requeue_work(&key, &ids, after(now, SCHEDULE_TICK * 5));
                continue;
            }
            self.running.set(self.running.get() + 1);
            let daemon = self.clone();
            self.spawn(async move {
                daemon.run_item(item).await;
                daemon.busy.borrow_mut().remove(&key);
                daemon.release_slot();
            });
        }
    }

    async fn run_item(self: &Rc<Self>, item: WorkItem) {
        let key = item.conversation.key.clone();
        let ids: Vec<RowId> = item.events.iter().map(|e| e.id).collect();
        tracing::info!(conversation = %key, events = ids.len(), "starting work");
        let mut shutdown = self.shutdown.clone();
        let result = tokio::select! {
            result = handlers::handle(&item, &self.deps) => result,
            // Dropping the handler kills its claude child. The events stay in progress, and the
            // next start puts them back in the queue.
            _ = shutdown.wait_for(|stop| *stop) => return,
        };
        match result {
            Ok(handled) => {
                self.apply(&item, handled).await;
                if let Err(err) = self.store.finish_work(&key, &ids, EventStatus::Done, None) {
                    tracing::error!(error = %err, "could not finish work");
                }
            }
            Err(err) => self.on_run_error(&item, err).await,
        }
    }

    async fn on_run_error(&self, item: &WorkItem, err: HandlerError) {
        let key = &item.conversation.key;
        let ids: Vec<RowId> = item.events.iter().map(|e| e.id).collect();
        let now = self.now();
        // The handler already recorded the cost of a run that started and failed.
        let attempts = item.events.iter().map(|e| e.attempts).max().unwrap_or(0);
        if err.is_transient() && attempts + 1 < MAX_TRIES {
            tracing::warn!(conversation = %key, error = %err, "work failed, will retry");
            if let Err(err) = self.store.retry_work(key, &ids, after(now, RETRY_AFTER)) {
                tracing::error!(error = %err, "could not requeue work");
            }
            return;
        }
        let text = cut(&err.to_string(), MAX_ERROR_CHARS);
        tracing::warn!(conversation = %key, error = %text, "work failed");
        if let Err(err) = self
            .store
            .finish_work(key, &ids, EventStatus::Failed, Some(&text))
        {
            tracing::error!(error = %err, "could not record failed work");
        }
        let advice = match &err {
            HandlerError::Harness(HarnessError::Budget { budget_usd, .. }) => format!(
                " The run stopped at its budget of ${budget_usd:.2}; raise limits.*_run_usd if this work needs more."
            ),
            HandlerError::NoResearch { .. } => {
                " It proposed actions without reading anything, so nothing was kept.".into()
            }
            _ => String::new(),
        };
        self.tell(&format!(
            "Could not handle {}: {text}.{advice}",
            describe_conversation(key)
        ))
        .await;
    }

    fn record_run(&self, run: &RunRecord) {
        if let Err(err) = self.store.record_run(run) {
            tracing::error!(error = %err, "could not record a run");
        }
    }

    /// Stores what a run produced and acts on it: answers and other `auto` proposals go out, `ask`
    /// proposals become the conversation's card, and refusals are reported.
    async fn apply(&self, item: &WorkItem, handled: handlers::Handled) {
        let key = &item.conversation.key;
        // A card that is still waiting is revised in place. Any other ask is a new message, because
        // Slack raises no notification for an edit of an old one.
        let was_pending = self
            .store
            .pending_for(key)
            .is_ok_and(|pending| !pending.is_empty());
        self.record_run(&handled.run);
        if let Err(err) = self.store.set_session(key, handled.session.as_ref()) {
            tracing::error!(error = %err, "could not store the session");
        }
        let _ = self
            .store
            .put_cached(&summary_key(handled.run.run_id), "1", &handled.summary);
        if handled.owner_only {
            let _ = self.store.put_cached(
                &DmPost::owner_only_run_key(handled.run.run_id),
                DmPost::VERSION,
                "1",
            );
        }
        // The run saw what earlier runs still had waiting and was told its answer replaces them,
        // so they are retired even when it asks nothing new.
        if let Err(err) = self.store.supersede_pending(key, handled.run.run_id) {
            tracing::error!(error = %err, "could not retire older proposals");
        }
        // Pause can arrive while a run works. A paused daemon may still ask, but never acts alone.
        let hold = self.actions_paused();
        let mut answered = false;
        let mut refused = Vec::new();
        for mut proposal in handled.proposals {
            if hold && proposal.decision == PolicyDecision::Auto {
                proposal.decision = PolicyDecision::Ask;
                proposal.reason = format!("{} (standin is paused, so it asks)", proposal.reason);
            }
            let stored = match self.store.insert_proposal(proposal) {
                Ok(stored) => stored,
                Err(err) => {
                    tracing::error!(error = %err, "could not store a proposal");
                    continue;
                }
            };
            match stored.status {
                ProposalStatus::Approved => {
                    let ok = self.execute(&stored, &Approver::Policy).await;
                    if stored.draft.action == ActionKind::DmOwner && ok {
                        answered = true;
                    }
                }
                ProposalStatus::Refused => refused.push(stored),
                _ => {}
            }
        }
        for proposal in &refused {
            self.tell(&format!(
                "Did not {} ({}): {}",
                crate::slack::cards::action_label(proposal.draft.action).to_lowercase(),
                describe_target(&proposal.draft.target),
                proposal.reason
            ))
            .await;
        }
        let carded = self.draw_card(key, !was_pending).await;
        if !answered && !carded && !handled.summary.trim().is_empty() {
            self.tell(&format!(
                "{}: {}",
                capitalize(&describe_conversation(key)),
                handled.summary
            ))
            .await;
        }
    }

    /// Executes an approved proposal and records the outcome. Returns true when it went out.
    async fn execute(&self, proposal: &Proposal, approver: &Approver) -> bool {
        let result = self.executor.execute(proposal, approver).await;
        let (to, text, ok) = match result {
            Ok(text) => (ProposalStatus::Executed, text, true),
            Err(err) => (
                ProposalStatus::Failed,
                cut(&err.to_string(), MAX_ERROR_CHARS),
                false,
            ),
        };
        if let Err(err) =
            self.store
                .transition_proposal(proposal.id, ProposalStatus::Approved, to, Some(&text))
        {
            tracing::error!(error = %err, "could not record a proposal outcome");
        }
        tracing::info!(proposal = proposal.id, action = ?proposal.draft.action, ok, result = %text, "proposal done");
        if !ok && proposal.draft.action == ActionKind::DmOwner {
            // The answer itself failed to post; say so through the notifier, which may still work.
            self.tell(&format!("Could not post my answer: {text}"))
                .await;
        }
        ok
    }
}

fn summary_key(run_id: uuid::Uuid) -> String {
    format!("summary:{run_id}")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Cards
// ---------------------------------------------------------------------------------------------

impl Daemon {
    /// Draws the conversation's one card: the oldest pending proposal, or the outcome of the
    /// newest one when nothing is pending. Returns true when a pending card is shown.
    async fn redraw(&self, key: &ConversationKey) -> bool {
        self.draw_card(key, false).await
    }

    /// Shows a card and remembers that its message is the card of `key`, so the owner's DM
    /// history shows it as a reference instead of the other people's text it quotes.
    async fn show_card(
        &self,
        key: &ConversationKey,
        card: &CardView,
        existing: Option<&MessageRef>,
    ) -> Result<MessageRef, crate::traits::NotifyError> {
        let at = self.notifier.show_card(card, existing).await?;
        if let Err(err) = self.store.put_cached(
            &DmPost::key(&at.ts),
            DmPost::VERSION,
            &DmPost::Card(key.clone()).encode(),
        ) {
            tracing::warn!(error = %err, "could not remember a card message");
        }
        Ok(at)
    }

    /// Draws the conversation's card. With `new_message`, a pending card is posted as a new message
    /// instead of updating the old one, which keeps showing how its own proposal ended.
    async fn draw_card(&self, key: &ConversationKey, new_message: bool) -> bool {
        let pending = self.store.pending_for(key).unwrap_or_default();
        let Ok(Some(conversation)) = self.store.conversation(key) else {
            return false;
        };
        let (proposal, state, position) = match pending.first() {
            Some(first) => (
                first.clone(),
                CardState::Pending,
                (pending.len() > 1).then(|| format!(" (1 of {})", pending.len())),
            ),
            None => {
                // Without a card there is nothing to update.
                let Some(_) = &conversation.card else {
                    return false;
                };
                let Some(last) = self.latest_decided(key) else {
                    return false;
                };
                let state = card_state(&last);
                (last, state, None)
            }
        };
        let mut card = self.card_view(&proposal, state);
        if let Some(position) = position {
            card.title.push_str(&position);
        }
        let existing = conversation
            .card
            .as_ref()
            .filter(|_| !new_message || pending.is_empty());
        match self.show_card(key, &card, existing).await {
            Ok(at) => {
                if conversation.card.as_ref() != Some(&at)
                    && let Err(err) = self.store.set_card(key, &at)
                {
                    tracing::error!(error = %err, "could not remember the card");
                }
            }
            Err(err) => tracing::warn!(error = %err, "could not draw a card"),
        }
        !pending.is_empty()
    }

    fn latest_decided(&self, key: &ConversationKey) -> Option<Proposal> {
        let mut all = Vec::new();
        for status in [
            ProposalStatus::Executed,
            ProposalStatus::Failed,
            ProposalStatus::Rejected,
            ProposalStatus::Expired,
            ProposalStatus::Approved,
            ProposalStatus::Superseded,
        ] {
            all.extend(
                self.store
                    .proposals_with_status(status)
                    .unwrap_or_default()
                    .into_iter()
                    // An answer posted straight to the DM never had a card. One that waited for
                    // a tap did, and its outcome must replace the buttons.
                    .filter(|p| {
                        &p.conversation == key
                            && !(p.draft.action == ActionKind::DmOwner
                                && p.decision == PolicyDecision::Auto)
                    }),
            );
        }
        all.into_iter().max_by_key(|p| p.id)
    }

    fn card_view(&self, proposal: &Proposal, state: CardState) -> CardView {
        let draft = &proposal.draft;
        let summary = self
            .store
            .cached(&summary_key(proposal.run_id), "1")
            .ok()
            .flatten()
            .unwrap_or_default();
        let title = summary
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| cut(l.trim(), 140))
            .unwrap_or_else(|| describe_conversation(&proposal.conversation));
        let text = match draft.action {
            ActionKind::MrOpen => draft
                .change
                .as_ref()
                .map(|c| {
                    format!(
                        "{}\n\n{}",
                        c.mr_title.clone().unwrap_or_default(),
                        c.mr_description.clone().unwrap_or_default()
                    )
                    .trim()
                    .to_owned()
                })
                .unwrap_or_default(),
            ActionKind::PushStandinBranch | ActionKind::PushReviewBranch => proposal
                .prepared
                .as_ref()
                .map(|p| p.commit_message.clone())
                .unwrap_or_default(),
            _ => draft.text.clone().unwrap_or_default(),
        };
        CardView {
            proposal_id: proposal.id,
            version: proposal.version,
            action: draft.action,
            title,
            destination: describe_target(&draft.target),
            destination_url: self.destination_url(&draft.target),
            requested_by: proposal.requested_by.clone(),
            trust: proposal.trust,
            text,
            diff_stat: proposal.prepared.as_ref().map(|p| p.diff_stat.clone()),
            evidence: draft.evidence.clone(),
            questions: draft.questions.clone(),
            confidence: draft.confidence,
            state,
            expires_at: proposal.expires_at,
        }
    }

    fn destination_url(&self, target: &ActionTarget) -> Option<String> {
        let host = self.config.gitlab.host.as_deref()?;
        match target {
            ActionTarget::GitlabMr { project, iid, .. } => {
                Some(format!("https://{host}/{project}/-/merge_requests/{iid}"))
            }
            ActionTarget::GitlabIssue { project, iid, .. } => {
                Some(format!("https://{host}/{project}/-/issues/{iid}"))
            }
            ActionTarget::GitlabBranch { project, branch } => {
                Some(format!("https://{host}/{project}/-/tree/{branch}"))
            }
            _ => None,
        }
    }

    /// True when a tap or a modal came from the owner, in the owner's workspace.
    fn is_owner_input(&self, user_id: &str, team_id: &str) -> bool {
        user_id == self.identity.owner_user_id && team_id == self.identity.owner_team_id
    }

    /// Handles a button tap on a card.
    pub async fn on_action(self: &Rc<Self>, action: CardAction) {
        if !self.is_owner_input(&action.user_id, &action.team_id)
            || action.channel != self.identity.owner_dm_channel
        {
            tracing::warn!(user = %action.user_id, "ignored a card tap that is not the owner's");
            return;
        }
        let Ok(Some(proposal)) = self.store.proposal(action.proposal_id) else {
            return;
        };
        if proposal.version != action.version || proposal.status != ProposalStatus::Pending {
            // A tap on an old version or a decided card. Drawing it again shows what is current.
            self.redraw(&proposal.conversation).await;
            return;
        }
        match action.button {
            CardButton::Approve => {
                if self.actions_paused() {
                    self.tell("standin is paused, so nothing goes out. Send \"resume\", then tap Approve again.")
                        .await;
                    return;
                }
                if !self
                    .store
                    .transition_proposal(
                        proposal.id,
                        ProposalStatus::Pending,
                        ProposalStatus::Approved,
                        None,
                    )
                    .unwrap_or(false)
                {
                    return;
                }
                let working = self.card_view(&proposal, CardState::Working);
                let conversation = self
                    .store
                    .conversation(&proposal.conversation)
                    .ok()
                    .flatten();
                let existing = conversation.and_then(|c| c.card);
                let _ = self
                    .show_card(&proposal.conversation, &working, existing.as_ref())
                    .await;
                let mut approved = proposal.clone();
                approved.status = ProposalStatus::Approved;
                self.execute(
                    &approved,
                    &Approver::OwnerTap {
                        user_id: action.user_id.clone(),
                    },
                )
                .await;
                self.redraw(&proposal.conversation).await;
            }
            CardButton::Reject => {
                if self
                    .store
                    .transition_proposal(
                        proposal.id,
                        ProposalStatus::Pending,
                        ProposalStatus::Rejected,
                        Some("rejected by you"),
                    )
                    .unwrap_or(false)
                {
                    let _ = self.executor.discard(&proposal).await;
                    self.redraw(&proposal.conversation).await;
                }
            }
            CardButton::Edit | CardButton::Answer => {
                let kind = if action.button == CardButton::Edit {
                    SubmissionKind::Edit
                } else {
                    SubmissionKind::Answer
                };
                let card = self.card_view(&proposal, CardState::Pending);
                if let Err(err) = self
                    .notifier
                    .open_modal(&action.trigger_id, &card, kind)
                    .await
                {
                    self.tell(&format!("Could not open the form: {err}")).await;
                }
            }
        }
    }

    /// Handles a submitted Edit or Answer modal.
    pub async fn on_submission(self: &Rc<Self>, submission: CardSubmission) {
        if !self.is_owner_input(&submission.user_id, &submission.team_id) {
            tracing::warn!(user = %submission.user_id, "ignored a form that is not the owner's");
            return;
        }
        let Ok(Some(proposal)) = self.store.proposal(submission.proposal_id) else {
            return;
        };
        if proposal.version != submission.version || proposal.status != ProposalStatus::Pending {
            return;
        }
        match submission.kind {
            SubmissionKind::Edit => {
                let max = match proposal.draft.action {
                    ActionKind::GitlabNote => handlers::MAX_GITLAB_TEXT,
                    _ => handlers::MAX_SLACK_TEXT,
                };
                let text = handlers::clean_text(&submission.text, max);
                if text.is_empty() {
                    return;
                }
                if self
                    .store
                    .set_proposal_text(proposal.id, &text)
                    .unwrap_or(false)
                {
                    self.redraw(&proposal.conversation).await;
                }
            }
            SubmissionKind::Answer => {
                self.follow_up(proposal.conversation.clone(), submission.text)
                    .await;
            }
        }
    }

    /// A short follow-up in the conversation's session with the owner's words, which produces the
    /// next version of its card.
    async fn follow_up(self: &Rc<Self>, key: ConversationKey, text: String) {
        if self.runs_paused() {
            let reasons: Vec<String> = self.pause_reasons().iter().map(describe_pause).collect();
            self.tell(&format!(
                "standin is paused ({}), so it cannot revise the card now.",
                reasons.join("; ")
            ))
            .await;
            return;
        }
        let Ok(Some(conversation)) = self.store.conversation(&key) else {
            return;
        };
        if conversation.state == ConversationState::Running
            || !self.busy.borrow_mut().insert(key.clone())
        {
            self.tell(
                "That conversation is being worked on right now. Try again when its card updates.",
            )
            .await;
            return;
        }
        // A follow-up is a run like any other, so it waits for one of the `parallel_runs` slots.
        // `busy` keeps the scheduler off this conversation meanwhile.
        if !self.wait_for_slot().await {
            self.busy.borrow_mut().remove(&key);
            return;
        }
        self.running.set(self.running.get() + 1);
        let Ok(Some(conversation)) = self.store.conversation(&key) else {
            self.busy.borrow_mut().remove(&key);
            self.release_slot();
            return;
        };
        let pending = self.store.pending_for(&key).unwrap_or_default();
        // The work the card is about: its pending proposals, or else the newest decided one.
        let wanted: HashSet<RowId> = if pending.is_empty() {
            self.latest_decided(&key)
                .map(|p| p.event_ids.into_iter().collect())
                .unwrap_or_default()
        } else {
            pending
                .iter()
                .flat_map(|p| p.event_ids.iter().copied())
                .collect()
        };
        let events = follow_up_events(
            self.store.recent_events(&key, 50).unwrap_or_default(),
            &wanted,
        );
        if let Some(first) = pending.first() {
            let revising = self.card_view(first, CardState::Revising);
            let _ = self
                .show_card(&key, &revising, conversation.card.as_ref())
                .await;
        }
        let item = WorkItem {
            conversation,
            events,
        };
        let mut shutdown = self.shutdown.clone();
        let result = tokio::select! {
            result = handlers::follow_up(&item, &text, &self.deps) => Some(result),
            _ = shutdown.wait_for(|stop| *stop) => None,
        };
        match result {
            Some(Ok(handled)) => self.apply(&item, handled).await,
            Some(Err(err)) => {
                self.tell(&format!(
                    "Could not revise the card for {}: {}",
                    describe_conversation(&key),
                    cut(&err.to_string(), MAX_ERROR_CHARS)
                ))
                .await;
                self.redraw(&key).await;
            }
            None => {}
        }
        self.busy.borrow_mut().remove(&key);
        self.release_slot();
    }

    /// Waits until a run slot is free. Returns false when the daemon stops first.
    async fn wait_for_slot(&self) -> bool {
        let limit = self.config.limits.parallel_runs.max(1);
        self.follow_ups_waiting
            .set(self.follow_ups_waiting.get() + 1);
        let mut shutdown = self.shutdown.clone();
        let mut free = true;
        // The runtime is single threaded, so nothing runs between the check and the wait.
        while self.running.get() >= limit {
            tokio::select! {
                _ = self.slot_freed.notified() => {}
                _ = shutdown.wait_for(|stop| *stop) => {
                    free = false;
                    break;
                }
            }
        }
        self.follow_ups_waiting
            .set(self.follow_ups_waiting.get() - 1);
        free
    }

    /// Ends a run or follow-up: frees its slot for a waiting follow-up, then for the scheduler.
    fn release_slot(&self) {
        self.running.set(self.running.get() - 1);
        self.slot_freed.notify_waiters();
        self.wake.notify_one();
    }
}

/// The events a follow-up hands to its run: those of the card's proposals (`wanted`, or all when
/// empty), and only events already handled. Events still queued or skipped belong to the
/// scheduler, and linking them to the follow-up's proposals would claim them twice.
fn follow_up_events(mut events: Vec<Event>, wanted: &HashSet<RowId>) -> Vec<Event> {
    events.retain(|e| {
        matches!(e.status, EventStatus::Done | EventStatus::Failed)
            && (wanted.is_empty() || wanted.contains(&e.id))
    });
    events
}

/// The card state that shows how a decided proposal ended.
fn card_state(proposal: &Proposal) -> CardState {
    let result = proposal.result.clone().unwrap_or_default();
    match proposal.status {
        ProposalStatus::Pending => CardState::Pending,
        ProposalStatus::Approved => CardState::Working,
        ProposalStatus::Executed => CardState::Done(result),
        ProposalStatus::Failed => CardState::Failed(result),
        ProposalStatus::Rejected => CardState::Rejected,
        ProposalStatus::Superseded => CardState::Withdrawn,
        ProposalStatus::Expired => CardState::Expired,
        ProposalStatus::Refused => CardState::Refused(proposal.reason.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_during_startup_wins_over_slow_work() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let slow = async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            "started"
        };
        let stopping = async {
            tokio::task::yield_now().await;
            stop_tx.send(true).unwrap();
        };
        let (out, ()) = tokio::join!(unless_stopped(&stop_rx, slow), stopping);
        assert_eq!(out, None);
    }

    #[tokio::test]
    async fn startup_work_finishes_when_no_stop_comes() {
        let (stop_tx, stop_rx) = watch::channel(false);
        assert_eq!(unless_stopped(&stop_rx, async { 7 }).await, Some(7));
        // A sender gone without a stop never counts as one.
        drop(stop_tx);
        assert_eq!(unless_stopped(&stop_rx, async { 8 }).await, Some(8));
    }

    #[test]
    fn cleanup_removes_only_stale_transcripts_of_deleted_run_directories() {
        use crate::harness::claude::transcript_dir_name;
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("state/runs");
        let projects = dir.path().join("projects");
        std::fs::create_dir_all(runs.join("live")).unwrap();
        let old = std::time::SystemTime::now() - STALE_DIR_AFTER - Duration::from_secs(60);
        let folder = |name: String, stale: bool| {
            let path = projects.join(name);
            std::fs::create_dir_all(&path).unwrap();
            let file = path.join("session.jsonl");
            std::fs::write(&file, "{}").unwrap();
            if stale {
                for p in [&file, &path] {
                    std::fs::File::open(p).unwrap().set_modified(old).unwrap();
                }
            }
            path
        };
        let live = folder(transcript_dir_name(&runs.join("live")), true);
        let gone = folder(transcript_dir_name(&runs.join("gone")), true);
        let busy = folder(transcript_dir_name(&runs.join("busy")), false);
        let other = folder("-Users-me-code-app".into(), true);

        remove_orphan_transcripts(&projects, &[&runs]);

        assert!(live.exists(), "its run directory still exists");
        assert!(!gone.exists(), "its run directory is gone and it is stale");
        assert!(busy.exists(), "it changed recently");
        assert!(other.exists(), "it is not standin's");
    }

    #[test]
    fn pause_reasons_read_every_source() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().unwrap();
        let store = crate::store::SqliteStore::open_in_memory().unwrap();
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "owner": { "slack_user_id": "U1", "slack_team_id": "T1" }
        }))
        .unwrap();
        config.limits.runs_per_day = 1;
        let now = chrono::Utc::now();
        assert!(pause_reasons(&store, &paths, &config, now).is_empty());

        store.set_cursor(PAUSED_CURSOR, "1").unwrap();
        std::fs::write(&paths.pause_file, "").unwrap();
        store
            .record_run(&RunRecord {
                run_id: uuid::Uuid::new_v4(),
                conversation: ConversationKey::MergeRequest {
                    project: "g/r".into(),
                    iid: 1,
                },
                lane: Lane::Research,
                model: "m".into(),
                session_id: None,
                started_at: now,
                finished_at: now,
                cost_usd: 0.1,
                ok: true,
                error: None,
                bridge_calls: 1,
            })
            .unwrap();
        let reasons = pause_reasons(&store, &paths, &config, now);
        assert_eq!(reasons.len(), 3, "{reasons:?}");
        assert!(reasons.contains(&PauseReason::Owner));
        assert!(reasons.contains(&PauseReason::PauseFile));
        assert!(
            describe_pause(&reasons[2]).contains("1 of 1 runs"),
            "{}",
            describe_pause(&reasons[2])
        );
        // A day later the run no longer counts.
        let later = now + chrono::Duration::hours(25);
        assert_eq!(pause_reasons(&store, &paths, &config, later).len(), 2);
    }

    use crate::handlers::testkit::{FakeHarness, FakeRepos, FakeSlack, t0};
    use crate::traits::ManualClock;

    struct Rig {
        _dir: tempfile::TempDir,
        daemon: Rc<Daemon>,
        store: Rc<crate::store::SqliteStore>,
        harness: Rc<FakeHarness>,
        slack: Rc<FakeSlack>,
        _stop: watch::Sender<bool>,
    }

    /// A daemon over an in-memory store, a fake Slack and a fake harness, not serving.
    fn rig(parallel_runs: u32, outputs: Vec<serde_json::Value>) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().unwrap();
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "owner": { "slack_user_id": "UOWNER", "slack_team_id": "T1" }
        }))
        .unwrap();
        config.limits.parallel_runs = parallel_runs;
        let store = Rc::new(crate::store::SqliteStore::open_in_memory().unwrap());
        let harness = Rc::new(FakeHarness::answering(
            outputs.into_iter().map(Ok).collect(),
        ));
        let (stop, shutdown) = watch::channel(false);
        let slack = Rc::new(FakeSlack::default());
        let parts = Parts {
            config: Rc::new(config),
            paths: Rc::new(paths),
            store: store.clone(),
            slack: slack.clone(),
            gitlab: None,
            harness: harness.clone(),
            repos: Rc::new(FakeRepos::default()),
            clock: Rc::new(ManualClock::new(t0())),
            exe: PathBuf::from("/bin/standin"),
            identity: Identity {
                owner_user_id: "UOWNER".into(),
                owner_team_id: "T1".into(),
                owner_dm_channel: "DBOT".into(),
                bot_user_id: "UBOT".into(),
                gitlab_username: None,
            },
            claude_projects: Some(dir.path().join("claude-projects")),
        };
        let daemon = Rc::new(Daemon::assemble(
            parts,
            Policy::default(),
            ConnectorAllowlist::default(),
            shutdown,
        ));
        Rig {
            _dir: dir,
            daemon,
            store,
            harness,
            slack,
            _stop: stop,
        }
    }

    fn dm_key() -> ConversationKey {
        ConversationKey::OwnerDm {
            channel: "DBOT".into(),
            opened_ts: "1700000500.000100".into(),
        }
    }

    fn owner_event(ts: &str) -> NewEvent {
        let dm = OwnerDm {
            channel: "DBOT".into(),
            ts: ts.into(),
            text: "check the build".into(),
            command: None,
        };
        NewEvent {
            key: EventKey::slack("DBOT", ts),
            conversation: dm_key(),
            trust: Trust::Owner,
            sender: crate::handlers::testkit::actor("UOWNER"),
            payload: EventPayload::OwnerDm(dm),
            occurred_at: t0(),
            received_at: t0(),
        }
    }

    fn answer() -> serde_json::Value {
        serde_json::json!({
            "summary": "answered",
            "proposals": [{
                "action": "dm_owner", "target": {"type": "owner_dm"}, "text": "done",
                "change": null, "confidence": 0.9, "questions": [], "evidence": [],
                "ask_owner": false
            }]
        })
    }

    /// Every tap on a card ends with the card redrawn without buttons, also for an answer in the
    /// owner's DM that policy sent as a card.
    #[tokio::test(flavor = "current_thread")]
    async fn rejecting_a_dm_answer_card_removes_its_buttons() {
        let rig = rig(1, vec![]);
        let event = rig
            .store
            .insert_event(owner_event("1700000500.000100"), EventStatus::Done, t0())
            .unwrap()
            .unwrap();
        let draft: ProposalDraft =
            serde_json::from_value(answer()["proposals"][0].clone()).unwrap();
        let proposal = rig
            .store
            .insert_proposal(NewProposal {
                conversation: dm_key(),
                run_id: uuid::Uuid::new_v4(),
                event_ids: vec![event.id],
                lane: Lane::Owner,
                requested_by: crate::handlers::testkit::actor("UOWNER"),
                trust: Trust::Owner,
                draft,
                prepared: None,
                decision: PolicyDecision::Ask,
                reason: "test".into(),
                version: 1,
                expires_at: t0() + chrono::Duration::hours(24),
            })
            .unwrap();
        let card = MessageRef {
            channel: "DBOT".into(),
            ts: "1700000600.000100".into(),
        };
        rig.store.set_card(&dm_key(), &card).unwrap();

        rig.daemon
            .on_action(CardAction {
                button: CardButton::Reject,
                proposal_id: proposal.id,
                version: 1,
                user_id: "UOWNER".into(),
                team_id: "T1".into(),
                channel: "DBOT".into(),
                message_ts: card.ts.clone(),
                trigger_id: "trigger".into(),
            })
            .await;

        let updates = rig.slack.updates.borrow();
        let (at, blocks) = updates.last().expect("the card was redrawn");
        assert_eq!(at, &card);
        let blocks = blocks.as_ref().unwrap().to_string();
        assert!(!blocks.contains("\"actions\""), "{blocks}");
        assert!(blocks.contains("Rejected"), "{blocks}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_follow_up_waits_for_a_free_run_slot() {
        let rig = rig(1, vec![answer()]);
        rig.store
            .insert_event(owner_event("1700000500.000100"), EventStatus::Done, t0())
            .unwrap();
        // A scheduled run holds the only slot.
        rig.daemon.running.set(1);
        let follow_up = rig.daemon.follow_up(dm_key(), "and the deploy?".into());
        tokio::pin!(follow_up);
        for _ in 0..5 {
            tokio::select! {
                biased;
                _ = &mut follow_up => panic!("the follow-up ran past parallel_runs"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert!(rig.harness.requests.borrow().is_empty());
        assert_eq!(rig.daemon.follow_ups_waiting.get(), 1);
        rig.daemon.release_slot();
        follow_up.await;
        assert_eq!(rig.harness.requests.borrow().len(), 1);
        assert_eq!(rig.daemon.running.get(), 0);
        assert_eq!(rig.daemon.follow_ups_waiting.get(), 0);
    }

    #[test]
    fn a_collision_with_a_follow_up_keeps_the_retry() {
        let rig = rig(2, vec![]);
        rig.store
            .insert_event(owner_event("1700000500.000100"), EventStatus::New, t0())
            .unwrap();
        // A follow-up holds the conversation, so the scheduler puts the work back.
        rig.daemon.busy.borrow_mut().insert(dm_key());
        rig.daemon.schedule();
        assert_eq!(rig.daemon.running.get(), 0);
        let later = rig.daemon.now() + chrono::Duration::minutes(10);
        let item = rig.store.claim_next(later).unwrap().unwrap();
        assert_eq!(item.events[0].attempts, 0, "a bounce is not a failed try");
    }

    #[test]
    fn follow_ups_take_only_handled_events_of_their_card() {
        let rig = rig(1, vec![]);
        let done = rig
            .store
            .insert_event(owner_event("1.000001"), EventStatus::Done, t0())
            .unwrap()
            .unwrap();
        let other = rig
            .store
            .insert_event(owner_event("1.000002"), EventStatus::Failed, t0())
            .unwrap()
            .unwrap();
        let queued = rig
            .store
            .insert_event(owner_event("1.000003"), EventStatus::New, t0())
            .unwrap()
            .unwrap();
        let skipped = rig
            .store
            .insert_event(owner_event("1.000004"), EventStatus::Skipped, t0())
            .unwrap()
            .unwrap();
        let events = rig.store.recent_events(&dm_key(), 50).unwrap();
        let ids = |events: Vec<Event>| events.iter().map(|e| e.id).collect::<Vec<_>>();
        let all = ids(follow_up_events(events.clone(), &HashSet::new()));
        assert!(all.contains(&done.id) && all.contains(&other.id));
        assert!(!all.contains(&queued.id) && !all.contains(&skipped.id));
        let wanted = HashSet::from([done.id, queued.id]);
        assert_eq!(ids(follow_up_events(events, &wanted)), vec![done.id]);
    }

    #[test]
    fn the_lock_admits_one_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK_FILE);
        assert!(!daemon_running(dir.path()));
        let held = acquire_lock(&path).unwrap();
        assert!(daemon_running(dir.path()));
        assert!(acquire_lock(&path).is_err());
        drop(held);
        assert!(!daemon_running(dir.path()));
        assert!(acquire_lock(&path).is_ok());
    }

    #[test]
    fn a_status_probe_cannot_make_a_starting_daemon_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK_FILE);
        std::fs::write(&path, "").unwrap();
        // A probe that holds its lock at the moment the daemon starts.
        let probe = std::fs::File::open(&path).unwrap();
        probe.try_lock_shared().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(probe);
        });
        let held = acquire_lock(&path);
        release.join().unwrap();
        assert!(held.is_ok(), "{held:?}");
        assert!(daemon_running(dir.path()));
    }

    #[test]
    fn conversations_and_states_read_well() {
        assert_eq!(
            describe_conversation(&ConversationKey::MergeRequest {
                project: "g/r".into(),
                iid: 4
            }),
            "MR g/r!4"
        );
        assert_eq!(capitalize("your request"), "Your request");
        assert_eq!(cut("abcdef", 5), "ab...");
        assert_eq!(cut("abc", 5), "abc");
    }
}
