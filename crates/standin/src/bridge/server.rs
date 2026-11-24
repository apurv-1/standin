//! The daemon side of the bridge: the Unix socket server and the read table.
//!
//! Owner: the harness and bridge engineer.
//! Implements `traits::ReadTable` with `DaemonReadTable`. Consumes `traits::SlackApi` and
//! `traits::GitlabApi` for the reads.
//!
//! Rules:
//! - The socket lives in the state directory with mode 0600; a stale socket file is removed at
//!   startup.
//! - Every request carries a run token. Unknown tokens get `ReadError::UnknownRun`.
//! - The table is fixed: one read-only API call per `ReadRequest` variant. Nothing can write.
//! - GitLab reads outside `gitlab.projects` are refused. Slack reads use the owner token, so they
//!   see exactly what the owner can see.
//! - Each run may make at most `MAX_CALLS_PER_RUN` calls.
//! - Every call, failed or not, lands in the run's ledger with a `call_id` the model cites.
//! - Results are rendered as plain text with names resolved and cut to `MAX_RESULT_BYTES`.

#![allow(unused_variables, unused_mut, dead_code)] // Stubs: remove once implemented.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use tokio::net::UnixListener;
use tokio::sync::watch;
use uuid::Uuid;

use crate::model::{ReadCall, ReadRequest, ReadResponse};
use crate::traits::{Clock, GitlabApi, LocalFuture, ReadError, ReadTable, SlackApi};

/// The most calls one run may make.
pub const MAX_CALLS_PER_RUN: usize = 60;

/// The ledger of one open run.
#[derive(Debug, Clone, Default)]
pub struct RunLedger {
    pub run_id: Option<Uuid>,
    pub calls: Vec<ReadCall>,
}

/// The fixed table of read-only calls.
pub struct DaemonReadTable {
    slack: Rc<dyn SlackApi>,
    /// `None` when GitLab is turned off; GitLab tools are then refused.
    gitlab: Option<Rc<dyn GitlabApi>>,
    clock: Rc<dyn Clock>,
    project_prefixes: Vec<String>,
    /// Open runs by token.
    runs: RefCell<HashMap<String, RunLedger>>,
}

impl DaemonReadTable {
    pub fn new(
        slack: Rc<dyn SlackApi>,
        gitlab: Option<Rc<dyn GitlabApi>>,
        clock: Rc<dyn Clock>,
        project_prefixes: Vec<String>,
    ) -> DaemonReadTable {
        DaemonReadTable {
            slack,
            gitlab,
            clock,
            project_prefixes,
            runs: RefCell::new(HashMap::new()),
        }
    }

    /// Serves one request against the APIs, without ledger bookkeeping.
    async fn serve(&self, request: &ReadRequest) -> Result<ReadResponse, ReadError> {
        todo!()
    }
}

impl ReadTable for DaemonReadTable {
    fn open_run(&self, run_id: Uuid) -> String {
        todo!()
    }

    fn close_run(&self, run_id: Uuid) -> Vec<ReadCall> {
        todo!()
    }

    fn call<'a>(
        &'a self,
        token: &'a str,
        request: ReadRequest,
    ) -> LocalFuture<'a, Result<ReadResponse, ReadError>> {
        todo!()
    }
}

/// Binds the socket at `path` with mode 0600, removing a stale file first.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    todo!()
}

/// Accepts connections until `shutdown` turns true and serves each line with `table`.
/// Connections are handled concurrently on the local task set.
pub async fn serve(
    listener: UnixListener,
    table: Rc<dyn ReadTable>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    todo!()
}

/// Handles one request line and returns the reply line. Never panics on bad input.
pub async fn handle_line(table: &dyn ReadTable, line: &str) -> String {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_limit_is_positive() {
        const { assert!(MAX_CALLS_PER_RUN > 0) };
    }
}
