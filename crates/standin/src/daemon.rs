//! The daemon: wires every module together and runs the loops.
//!
//! Owner: the integrator. This is a minimal stub until integration.
//!
//! What it will do, from docs/design.md:
//! - load config, secrets and paths; open the store; recover interrupted work;
//! - probe the harness for the connector allowlist;
//! - open the owner's DM, start Socket Mode, the bridge server, the Slack sweep timer
//!   (`poll.slack_sweep_minutes`) and the GitLab poll timer (`poll.gitlab_minutes`);
//! - run up to `limits.parallel_runs` handlers at once on a `LocalSet`, owner lane first;
//! - apply policy, execute `auto` proposals, draw cards for `ask` ones, expire old cards;
//! - handle taps, edits, answers and DM commands; honor every pause source;
//! - hold the power assertion per `power.keep_awake`;
//! - stop cleanly on SIGTERM and SIGINT, killing running children.

use crate::config::Paths;

/// Runs the daemon until a stop signal.
pub async fn run(paths: Paths) -> anyhow::Result<()> {
    let _ = paths;
    anyhow::bail!("the v2 daemon is not built yet; run v1 with `npm start`")
}
