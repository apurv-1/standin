//! The GitLab REST client over reqwest.
//!
//! Owner: the GitLab engineer.
//! Implements `traits::GitlabApi` with `GitlabClient`.
//!
//! Rules, ported from v1 `src/gitlab.ts`:
//! - Base URL `https://<gitlab.host>/api/v4`, token in the `PRIVATE-TOKEN` header.
//! - Paging with `per_page=100` and the `x-next-page` header, at most `MAX_PAGES` pages.
//! - Error bodies are cut to 200 characters with the token redacted, because they reach logs and
//!   the owner.
//! - 401 and 403 become `ApiError::Auth`, 404 `ApiError::NotFound`, 429 `ApiError::RateLimited`
//!   with `Retry-After`.
//! - A job log that answers 404 or 403 becomes "(no log available)" instead of an error.
//! - Job log tails keep the last `LOG_TAIL_LINES` lines and at most `LOG_TAIL_CHARS` characters.
//! - `approve_mr` sends `sha`, so GitLab refuses the approval when the head moved.
//! - `create_mr` sets `remove_source_branch: true`.
//! - Every request has a 30 second timeout.
//! - Project paths are URL-encoded ("group/repo" becomes "group%2Frepo").
//!
//! The base URL is a field so tests can use a local fake server; no test talks to GitLab.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::cell::RefCell;

use crate::model::{
    ChangedFile, Discussion, FailedJob, GitlabTodo, MrRef, NoteTarget, Pipeline, ProjectInfo,
    Timestamp,
};
use crate::secrets::Secret;
use crate::traits::{ApiError, GitlabApi, GitlabUser, LocalFuture, NewMergeRequest};

pub const PER_PAGE: u32 = 100;
pub const MAX_PAGES: u32 = 20;
pub const LOG_TAIL_LINES: usize = 80;
pub const LOG_TAIL_CHARS: usize = 8000;

/// The GitLab REST client.
pub struct GitlabClient {
    http: reqwest::Client,
    /// `https://<host>/api/v4/`.
    base: url::Url,
    token: Secret,
    me: RefCell<Option<GitlabUser>>,
}

impl GitlabClient {
    /// A client for `https://<host>/api/v4/`.
    pub fn new(host: &str, token: Secret) -> Result<GitlabClient, ApiError> {
        todo!()
    }

    /// A client for another base URL, for tests against a local fake.
    pub fn with_base(base: url::Url, token: Secret) -> Result<GitlabClient, ApiError> {
        todo!()
    }
}

/// URL-encodes a project path or id for use in a request path.
pub fn encode_project(project: &str) -> String {
    todo!()
}

/// Keeps the end of a job log, per the module rules.
pub fn log_tail(log: &str) -> String {
    todo!()
}

/// Decodes one merge request object.
pub fn parse_mr(raw: &serde_json::Value, ssh_url: &str) -> Result<MrRef, ApiError> {
    todo!()
}

/// Decodes one todo object. Todos whose target type standin does not handle get
/// `TodoTargetType::Other`.
pub fn parse_todo(raw: &serde_json::Value) -> Result<GitlabTodo, ApiError> {
    todo!()
}

/// Decodes one discussion object.
pub fn parse_discussion(raw: &serde_json::Value) -> Result<Discussion, ApiError> {
    todo!()
}

impl GitlabApi for GitlabClient {
    fn me(&self) -> LocalFuture<'_, Result<GitlabUser, ApiError>> {
        todo!()
    }

    fn pending_todos(&self) -> LocalFuture<'_, Result<Vec<GitlabTodo>, ApiError>> {
        todo!()
    }

    fn mark_todo_done(&self, id: u64) -> LocalFuture<'_, Result<(), ApiError>> {
        todo!()
    }

    fn my_open_mrs(
        &self,
        updated_after: Option<Timestamp>,
    ) -> LocalFuture<'_, Result<Vec<MrRef>, ApiError>> {
        todo!()
    }

    fn mr<'a>(&'a self, project: &'a str, iid: u64) -> LocalFuture<'a, Result<MrRef, ApiError>> {
        todo!()
    }

    fn mr_changes<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<ChangedFile>, ApiError>> {
        todo!()
    }

    fn mr_discussions<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Vec<Discussion>, ApiError>> {
        todo!()
    }

    fn head_pipeline<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
    ) -> LocalFuture<'a, Result<Option<Pipeline>, ApiError>> {
        todo!()
    }

    fn failed_jobs<'a>(
        &'a self,
        project: &'a str,
        pipeline_id: u64,
    ) -> LocalFuture<'a, Result<Vec<FailedJob>, ApiError>> {
        todo!()
    }

    fn job_log_tail<'a>(
        &'a self,
        project: &'a str,
        job_id: u64,
        max_bytes: usize,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn search_mrs<'a>(
        &'a self,
        query: &'a str,
        project: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<MrRef>, ApiError>> {
        todo!()
    }

    fn file<'a>(
        &'a self,
        project: &'a str,
        path: &'a str,
        git_ref: Option<&'a str>,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn project<'a>(&'a self, project: &'a str) -> LocalFuture<'a, Result<ProjectInfo, ApiError>> {
        todo!()
    }

    fn branch_exists<'a>(
        &'a self,
        project: &'a str,
        branch: &'a str,
    ) -> LocalFuture<'a, Result<bool, ApiError>> {
        todo!()
    }

    fn create_note<'a>(
        &'a self,
        target: &'a NoteTarget,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn reply_to_discussion<'a>(
        &'a self,
        target: &'a NoteTarget,
        discussion_id: &'a str,
        body: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn approve_mr<'a>(
        &'a self,
        project: &'a str,
        iid: u64,
        sha: &'a str,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        todo!()
    }

    fn create_mr<'a>(
        &'a self,
        project: &'a str,
        mr: &'a NewMergeRequest,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_limits_are_sane() {
        assert_eq!(PER_PAGE, 100);
        const { assert!(MAX_PAGES > 0) };
    }
}
