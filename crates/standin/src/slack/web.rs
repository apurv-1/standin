//! The Slack Web API over reqwest.
//!
//! Owner: the Slack engineer.
//! Implements `traits::SlackApi` with `SlackWeb`.
//!
//! Rules:
//! - Calls are form or JSON POSTs to `https://slack.com/api/<method>` with a bearer token picked by
//!   `SlackIdentity`. `socket_url` uses the app token.
//! - `ok: false` becomes `ApiError::Slack(code)`, except `ratelimited` and HTTP 429, which become
//!   `ApiError::RateLimited` with `Retry-After`, and `invalid_auth`, `not_authed`,
//!   `token_revoked` and `missing_scope`, which become `ApiError::Auth`.
//! - No automatic retries on posts: a post whose response was lost must fail visibly.
//!   Reads may retry once on a transient error.
//! - Every `chat.postMessage` sends `unfurl_links: false` and `unfurl_media: false`.
//! - User and channel names are cached in memory for the life of the process.
//! - Pagination follows `response_metadata.next_cursor`; search pages use `page`.
//! - Every request has a 30 second timeout.
//!
//! The base URL is a field so tests can point the client at a local fake server; no test talks to
//! slack.com.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::model::{MessageRef, SlackMessage};
use crate::secrets::Secret;
use crate::traits::{
    ApiError, LocalFuture, OutgoingMessage, SearchPage, SlackApi, SlackAuth, SlackIdentity,
};

/// The production base URL.
pub const SLACK_API_BASE: &str = "https://slack.com/api/";

/// The three Slack tokens.
#[derive(Debug, Clone)]
pub struct SlackTokens {
    pub bot: Secret,
    pub app: Secret,
    pub user: Secret,
}

/// The Slack Web API client.
pub struct SlackWeb {
    http: reqwest::Client,
    base: url::Url,
    tokens: SlackTokens,
    user_names: RefCell<HashMap<String, String>>,
    channel_names: RefCell<HashMap<String, String>>,
}

impl SlackWeb {
    /// A client for slack.com.
    pub fn new(tokens: SlackTokens) -> Result<SlackWeb, ApiError> {
        todo!()
    }

    /// A client for another base URL, for tests against a local fake.
    pub fn with_base(tokens: SlackTokens, base: url::Url) -> Result<SlackWeb, ApiError> {
        todo!()
    }

    /// Calls one method and returns the parsed body when `ok` is true.
    async fn call(
        &self,
        identity: Option<SlackIdentity>,
        method: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ApiError> {
        todo!()
    }
}

/// Decodes one message object from `conversations.*` or an event into a `SlackMessage`.
/// `channel` is used when the object has no `channel` field. `None` for a malformed object.
pub fn parse_message(raw: &serde_json::Value, channel: &str) -> Option<SlackMessage> {
    todo!()
}

/// Maps a Slack error code and HTTP status to an `ApiError`.
pub fn classify_error(
    status: u16,
    slack_error: Option<&str>,
    retry_after: Option<u64>,
) -> ApiError {
    todo!()
}

impl SlackApi for SlackWeb {
    fn auth_test(&self, identity: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>> {
        todo!()
    }

    fn open_dm<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn post_message<'a>(
        &'a self,
        identity: SlackIdentity,
        message: &'a OutgoingMessage,
    ) -> LocalFuture<'a, Result<MessageRef, ApiError>> {
        todo!()
    }

    fn update_message<'a>(
        &'a self,
        at: &'a MessageRef,
        text: &'a str,
        blocks: Option<&'a serde_json::Value>,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        todo!()
    }

    fn open_view<'a>(
        &'a self,
        trigger_id: &'a str,
        view: &'a serde_json::Value,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        todo!()
    }

    fn search_messages<'a>(
        &'a self,
        query: &'a str,
        page: u32,
    ) -> LocalFuture<'a, Result<SearchPage, ApiError>> {
        todo!()
    }

    fn thread<'a>(
        &'a self,
        channel: &'a str,
        thread_ts: &'a str,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        todo!()
    }

    fn history<'a>(
        &'a self,
        channel: &'a str,
        before_ts: Option<&'a str>,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        todo!()
    }

    fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn channel_name<'a>(&'a self, channel: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn permalink<'a>(
        &'a self,
        channel: &'a str,
        ts: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        todo!()
    }

    fn socket_url(&self) -> LocalFuture<'_, Result<url::Url, ApiError>> {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_parses() {
        assert!(url::Url::parse(SLACK_API_BASE).is_ok());
    }
}
