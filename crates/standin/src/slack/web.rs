//! The Slack Web API over reqwest.
//!
//! Owner: the Slack engineer.
//! Implements `traits::SlackApi` with `SlackWeb`.
//!
//! Rules:
//! - Calls are form POSTs to `https://slack.com/api/<method>` with a bearer token picked by
//!   `SlackIdentity`. `socket_url` uses the app token. Nested values such as `blocks` and `view`
//!   are sent as JSON strings, which every Slack method accepts.
//! - `ok: false` becomes `ApiError::Slack(code)`, except `ratelimited` and HTTP 429, which become
//!   `ApiError::RateLimited` with `Retry-After`, `invalid_auth`, `not_authed`, `token_revoked`,
//!   `token_expired`, `account_inactive` and `missing_scope`, which become `ApiError::Auth`, and
//!   codes ending in `_not_found`, which become `ApiError::NotFound`.
//! - No automatic retries on posts: a post whose response was lost must fail visibly.
//!   Reads may retry once on a transient error.
//! - Every `chat.postMessage` and `chat.update` sends `unfurl_links: false` and
//!   `unfurl_media: false`, and em dashes are replaced in everything sent.
//! - User and channel names are cached in memory for the life of the process.
//! - Pagination follows `response_metadata.next_cursor`; search pages use `page`.
//! - Every request has a 30 second timeout.
//!
//! The base URL is a field so tests can point the client at a local fake server; no test talks to
//! slack.com.
//!
//! Besides the trait, `SlackWeb` has `users_list` and `conversations_list`, which the doctor and
//! destination lookups use, and which fill the name caches as they go.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};

use super::{compare_ts, replace_em_dash};
use crate::model::{MessageRef, SlackMessage};
use crate::secrets::Secret;
use crate::traits::{
    ApiError, LocalFuture, OutgoingMessage, SearchPage, SlackApi, SlackAuth, SlackIdentity,
};

/// The production base URL.
pub const SLACK_API_BASE: &str = "https://slack.com/api/";
/// Every request gives up after this long.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A read waits at most this long for a rate limit before its one retry. Longer waits fail.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);
/// Pages followed for one list call, so a broken cursor cannot loop forever.
const MAX_PAGES: usize = 20;
/// Error bodies are cut to this many bytes.
const MAX_ERROR_BODY: usize = 300;

/// The user token scopes standin reads Slack with, besides `chat:write` for approved posts.
/// The doctor checks the owner token against this list.
pub const USER_READ_SCOPES: [&str; 10] = [
    "search:read",
    "channels:history",
    "groups:history",
    "im:history",
    "mpim:history",
    "channels:read",
    "groups:read",
    "im:read",
    "mpim:read",
    "users:read",
];

/// The three Slack tokens.
#[derive(Debug, Clone)]
pub struct SlackTokens {
    pub bot: Secret,
    pub app: Secret,
    pub user: Secret,
}

/// A workspace member from `users.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackUser {
    pub id: String,
    /// The handle, for example "priya".
    pub handle: String,
    pub real_name: String,
    pub display_name: String,
    pub is_bot: bool,
    pub deleted: bool,
}

impl SlackUser {
    /// The name people see in Slack: the display name, else the real name, else the handle.
    pub fn shown_name(&self) -> &str {
        [&self.display_name, &self.real_name, &self.handle]
            .into_iter()
            .find(|n| !n.is_empty())
            .map_or(self.id.as_str(), String::as_str)
    }
}

/// A channel from `conversations.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackChannel {
    pub id: String,
    /// Without the leading "#".
    pub name: String,
    pub is_private: bool,
    pub is_archived: bool,
}

/// The Slack Web API client.
pub struct SlackWeb {
    http: reqwest::Client,
    base: url::Url,
    tokens: SlackTokens,
    user_names: RefCell<HashMap<String, String>>,
    channel_names: RefCell<HashMap<String, String>>,
    /// Wait before the one retry of a read after a network error or a 5xx.
    retry_delay: Duration,
}

fn s(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn opt_s(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The display name of a `users.info` or `users.list` user object.
fn person_name(user: &Value) -> String {
    let profile = user.get("profile").unwrap_or(&Value::Null);
    [
        s(profile, "display_name"),
        s(profile, "real_name"),
        s(user, "real_name"),
        s(user, "name"),
    ]
    .into_iter()
    .find(|n| !n.trim().is_empty())
    .unwrap_or_default()
}

/// "#name" for a channel object, or "" for a DM or group DM.
fn channel_label(channel: &Value) -> String {
    let flag = |k: &str| channel.get(k).and_then(Value::as_bool) == Some(true);
    if flag("is_im") || flag("is_mpim") {
        return String::new();
    }
    let name = s(channel, "name");
    if name.is_empty() {
        String::new()
    } else {
        format!("#{name}")
    }
}

/// Encodes call arguments as a form body. Strings go as they are, numbers and booleans as text,
/// nulls are left out, and arrays and objects as JSON.
fn form_body(args: &Value) -> String {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    if let Some(map) = args.as_object() {
        for (key, value) in map {
            match value {
                Value::Null => {}
                Value::String(text) => {
                    form.append_pair(key, &replace_em_dash(text));
                }
                Value::Bool(_) | Value::Number(_) => {
                    form.append_pair(key, &value.to_string());
                }
                Value::Array(_) | Value::Object(_) => {
                    form.append_pair(key, &replace_em_dash(&value.to_string()));
                }
            }
        }
    }
    form.finish()
}

/// The `thread_ts` query parameter of a Slack permalink, when it is a valid ts.
fn permalink_thread(permalink: &str) -> Option<String> {
    let url = url::Url::parse(permalink).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == "thread_ts")
        .map(|(_, v)| v.into_owned())
        .filter(|v| super::intake::is_ts(v))
}

/// Keeps a permalink only when it is an https link on a slack.com host.
fn safe_permalink(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https" && (host == "slack.com" || host.ends_with(".slack.com")))
        .then(|| raw.to_owned())
}

/// Decodes one message object from `conversations.*` or an event into a `SlackMessage`.
/// `channel` is used when the object has no `channel` field. `None` for a malformed object.
pub fn parse_message(raw: &serde_json::Value, channel: &str) -> Option<SlackMessage> {
    if !raw.is_object() {
        return None;
    }
    let ts = opt_s(raw, "ts")?;
    // Events and history carry a channel id string; search results carry a channel object.
    let channel = match raw.get("channel") {
        Some(Value::String(id)) if !id.is_empty() => id.clone(),
        Some(Value::Object(obj)) => obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(channel)
            .to_owned(),
        _ => channel.to_owned(),
    };
    if channel.is_empty() {
        return None;
    }
    let permalink = opt_s(raw, "permalink").and_then(|p| safe_permalink(&p));
    // Search results leave out thread_ts; the permalink of a reply carries it.
    let thread_ts =
        opt_s(raw, "thread_ts").or_else(|| permalink.as_deref().and_then(permalink_thread));
    Some(SlackMessage {
        channel,
        ts,
        thread_ts,
        user: opt_s(raw, "user"),
        bot_id: opt_s(raw, "bot_id"),
        team: opt_s(raw, "team").or_else(|| opt_s(raw, "user_team")),
        subtype: opt_s(raw, "subtype"),
        channel_type: opt_s(raw, "channel_type"),
        text: s(raw, "text"),
        permalink,
    })
}

/// Maps a Slack error code and HTTP status to an `ApiError`.
pub fn classify_error(
    status: u16,
    slack_error: Option<&str>,
    retry_after: Option<u64>,
) -> ApiError {
    let wait = || Duration::from_secs(retry_after.unwrap_or(1).clamp(1, 3600));
    if status == 429 || slack_error == Some("ratelimited") {
        return ApiError::RateLimited {
            retry_after: wait(),
        };
    }
    match slack_error {
        Some(
            code @ ("invalid_auth"
            | "not_authed"
            | "token_revoked"
            | "token_expired"
            | "account_inactive"
            | "missing_scope"
            | "not_allowed_token_type"),
        ) => ApiError::Auth(code.to_owned()),
        Some(code) if code.ends_with("_not_found") => ApiError::NotFound(code.to_owned()),
        Some(code) => ApiError::Slack(code.to_owned()),
        None if status == 401 || status == 403 => ApiError::Auth(format!("http {status}")),
        None if status == 404 => ApiError::NotFound(format!("http {status}")),
        None => ApiError::Http {
            status,
            body: String::new(),
        },
    }
}

impl SlackWeb {
    /// A client for slack.com.
    pub fn new(tokens: SlackTokens) -> Result<SlackWeb, ApiError> {
        let base = url::Url::parse(SLACK_API_BASE).map_err(|e| ApiError::Decode(e.to_string()))?;
        SlackWeb::with_base(tokens, base)
    }

    /// A client for another base URL, for tests against a local fake.
    pub fn with_base(tokens: SlackTokens, base: url::Url) -> Result<SlackWeb, ApiError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("standin/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ApiError::Network(e.to_string()))?;
        Ok(SlackWeb {
            http,
            base,
            tokens,
            user_names: RefCell::new(HashMap::new()),
            channel_names: RefCell::new(HashMap::new()),
            retry_delay: Duration::from_secs(1),
        })
    }

    #[cfg(test)]
    fn without_retry_delay(mut self) -> SlackWeb {
        self.retry_delay = Duration::ZERO;
        self
    }

    fn token(&self, identity: Option<SlackIdentity>) -> &Secret {
        match identity {
            Some(SlackIdentity::Bot) => &self.tokens.bot,
            Some(SlackIdentity::Owner) => &self.tokens.user,
            None => &self.tokens.app,
        }
    }

    /// Calls one method and returns the parsed body when `ok` is true.
    async fn call(
        &self,
        identity: Option<SlackIdentity>,
        method: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ApiError> {
        let url = self
            .base
            .join(method)
            .map_err(|e| ApiError::Decode(format!("bad method {method}: {e}")))?;
        let response = self
            .http
            .post(url)
            .bearer_auth(self.token(identity).expose())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .body(form_body(&args))
            .send()
            .await
            // Without the URL: it never holds a secret, but the error text stays short.
            .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let text = response
            .text()
            .await
            .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
        if status == 429 {
            return Err(classify_error(status, None, retry_after));
        }
        let body: Value = match serde_json::from_str(&text) {
            Ok(body) => body,
            Err(_) if !(200..300).contains(&status) => {
                return Err(match classify_error(status, None, retry_after) {
                    ApiError::Http { status, .. } => ApiError::Http {
                        status,
                        body: cut(&text, MAX_ERROR_BODY),
                    },
                    other => other,
                });
            }
            Err(e) => return Err(ApiError::Decode(format!("{method}: {e}"))),
        };
        if body.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(body);
        }
        let code = body.get("error").and_then(Value::as_str);
        if code.is_none() && (200..300).contains(&status) {
            return Err(ApiError::Decode(format!("{method}: no ok field")));
        }
        Err(classify_error(status, code, retry_after))
    }

    /// A read: one retry on a transient error. Rate limits wait as Slack asks, up to a limit.
    async fn read(
        &self,
        identity: Option<SlackIdentity>,
        method: &str,
        args: Value,
    ) -> Result<Value, ApiError> {
        match self.call(identity, method, args.clone()).await {
            Err(err) if err.is_transient() => {
                let wait = match &err {
                    ApiError::RateLimited { retry_after } if *retry_after > MAX_RETRY_WAIT => {
                        return Err(err);
                    }
                    ApiError::RateLimited { retry_after } => *retry_after,
                    _ => self.retry_delay,
                };
                tracing::debug!(method, error = %err, "retrying a Slack read once");
                tokio::time::sleep(wait).await;
                self.call(identity, method, args).await
            }
            other => other,
        }
    }

    /// Follows `next_cursor` and collects `key` from every page.
    async fn paged(
        &self,
        identity: SlackIdentity,
        method: &str,
        args: Value,
        key: &str,
        max_items: usize,
    ) -> Result<Vec<Value>, ApiError> {
        let mut items = Vec::new();
        let mut cursor = String::new();
        for _ in 0..MAX_PAGES {
            let mut page_args = args.clone();
            if !cursor.is_empty() {
                page_args["cursor"] = json!(cursor);
            }
            let body = self.read(Some(identity), method, page_args).await?;
            if let Some(list) = body.get(key).and_then(Value::as_array) {
                items.extend(list.iter().cloned());
            }
            cursor = body
                .get("response_metadata")
                .map(|m| s(m, "next_cursor"))
                .unwrap_or_default();
            if cursor.is_empty() || items.len() >= max_items {
                break;
            }
        }
        Ok(items)
    }

    /// The OAuth scopes a token holds, from the `x-oauth-scopes` header of `auth.test`. For
    /// `standin doctor`. An invalid token is an `ApiError::Auth`.
    pub async fn token_scopes(&self, identity: SlackIdentity) -> Result<Vec<String>, ApiError> {
        let url = self
            .base
            .join("auth.test")
            .map_err(|e| ApiError::Decode(e.to_string()))?;
        let response = self
            .http
            .post(url)
            .bearer_auth(self.token(Some(identity)).expose())
            .send()
            .await
            .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
        let scopes = response
            .headers()
            .get("x-oauth-scopes")
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
        let body: Value =
            serde_json::from_str(&text).map_err(|e| ApiError::Decode(format!("auth.test: {e}")))?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = body.get("error").and_then(Value::as_str);
            return Err(classify_error(status, code, None));
        }
        Ok(scopes)
    }

    /// Every workspace member, `users.list` with the owner token. Fills the name cache.
    pub async fn users_list(&self) -> Result<Vec<SlackUser>, ApiError> {
        let raw = self
            .paged(
                SlackIdentity::Owner,
                "users.list",
                json!({ "limit": 1000 }),
                "members",
                usize::MAX,
            )
            .await?;
        let flag = |v: &Value, k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        let users: Vec<SlackUser> = raw
            .iter()
            .filter(|u| !s(u, "id").is_empty())
            .map(|u| {
                let profile = u.get("profile").unwrap_or(&Value::Null);
                SlackUser {
                    id: s(u, "id"),
                    handle: s(u, "name"),
                    real_name: {
                        let r = s(profile, "real_name");
                        if r.is_empty() { s(u, "real_name") } else { r }
                    },
                    display_name: s(profile, "display_name"),
                    is_bot: flag(u, "is_bot") || s(u, "id") == "USLACKBOT",
                    deleted: flag(u, "deleted"),
                }
            })
            .collect();
        let mut cache = self.user_names.borrow_mut();
        for user in &users {
            cache.insert(user.id.clone(), user.shown_name().to_owned());
        }
        Ok(users)
    }

    /// Public and private channels the owner can see, `conversations.list` with the owner token.
    /// Archived channels are left out. Fills the channel name cache.
    pub async fn conversations_list(&self) -> Result<Vec<SlackChannel>, ApiError> {
        let raw = self
            .paged(
                SlackIdentity::Owner,
                "conversations.list",
                json!({
                    "types": "public_channel,private_channel",
                    "exclude_archived": true,
                    "limit": 1000,
                }),
                "channels",
                usize::MAX,
            )
            .await?;
        let flag = |v: &Value, k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        let channels: Vec<SlackChannel> = raw
            .iter()
            .filter(|c| !s(c, "id").is_empty() && !s(c, "name").is_empty())
            .map(|c| SlackChannel {
                id: s(c, "id"),
                name: s(c, "name"),
                is_private: flag(c, "is_private"),
                is_archived: flag(c, "is_archived"),
            })
            .collect();
        let mut cache = self.channel_names.borrow_mut();
        for channel in &channels {
            cache.insert(channel.id.clone(), format!("#{}", channel.name));
        }
        Ok(channels)
    }

    fn parse_messages(body: &Value, channel: &str) -> Vec<SlackMessage> {
        body.get("messages")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|m| parse_message(m, channel))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl SlackApi for SlackWeb {
    fn auth_test(&self, identity: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>> {
        Box::pin(async move {
            let body = self.read(Some(identity), "auth.test", json!({})).await?;
            let auth = SlackAuth {
                user_id: s(&body, "user_id"),
                team_id: s(&body, "team_id"),
                bot_id: opt_s(&body, "bot_id"),
            };
            if auth.user_id.is_empty() || auth.team_id.is_empty() {
                return Err(ApiError::Decode("auth.test: no user or team id".into()));
            }
            Ok(auth)
        })
    }

    fn open_dm<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let body = self
                .read(
                    Some(SlackIdentity::Bot),
                    "conversations.open",
                    json!({ "users": user_id }),
                )
                .await?;
            body.get("channel")
                .and_then(|c| opt_s(c, "id"))
                .ok_or_else(|| ApiError::Decode("conversations.open: no channel id".into()))
        })
    }

    fn post_message<'a>(
        &'a self,
        identity: SlackIdentity,
        message: &'a OutgoingMessage,
    ) -> LocalFuture<'a, Result<MessageRef, ApiError>> {
        Box::pin(async move {
            let mut args = json!({
                "channel": message.channel,
                "text": message.text,
                "unfurl_links": false,
                "unfurl_media": false,
            });
            if let Some(thread_ts) = message.thread_ts.as_deref().filter(|t| !t.is_empty()) {
                args["thread_ts"] = json!(thread_ts);
            }
            if let Some(blocks) = &message.blocks {
                args["blocks"] = blocks.clone();
            }
            // Never retried: a post whose answer was lost must not go out twice.
            let body = self.call(Some(identity), "chat.postMessage", args).await?;
            let ts = opt_s(&body, "ts")
                .ok_or_else(|| ApiError::Decode("chat.postMessage: no ts".into()))?;
            Ok(MessageRef {
                channel: opt_s(&body, "channel").unwrap_or_else(|| message.channel.clone()),
                ts,
            })
        })
    }

    fn update_message<'a>(
        &'a self,
        at: &'a MessageRef,
        text: &'a str,
        blocks: Option<&'a serde_json::Value>,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            let args = json!({
                "channel": at.channel,
                "ts": at.ts,
                "text": text,
                // An empty list clears the old blocks, so a plain update does not keep stale buttons.
                "blocks": blocks.cloned().unwrap_or_else(|| json!([])),
                "unfurl_links": false,
                "unfurl_media": false,
            });
            self.call(Some(SlackIdentity::Bot), "chat.update", args)
                .await?;
            Ok(())
        })
    }

    fn open_view<'a>(
        &'a self,
        trigger_id: &'a str,
        view: &'a serde_json::Value,
    ) -> LocalFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            // A trigger id works once and for three seconds, so a retry would never help.
            self.call(
                Some(SlackIdentity::Bot),
                "views.open",
                json!({ "trigger_id": trigger_id, "view": view }),
            )
            .await?;
            Ok(())
        })
    }

    fn search_messages<'a>(
        &'a self,
        query: &'a str,
        page: u32,
    ) -> LocalFuture<'a, Result<SearchPage, ApiError>> {
        Box::pin(async move {
            let body = self
                .read(
                    Some(SlackIdentity::Owner),
                    "search.messages",
                    json!({
                        "query": query,
                        "sort": "timestamp",
                        "sort_dir": "desc",
                        "count": super::intake::SEARCH_PAGE_SIZE,
                        "page": page.max(1),
                    }),
                )
                .await?;
            let messages = body.get("messages").unwrap_or(&Value::Null);
            let matches = messages
                .get("matches")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut found = Vec::with_capacity(matches.len());
            for raw in &matches {
                // Search tells the channel name for free, so the cache learns it.
                if let Some(channel) = raw.get("channel").filter(|c| c.is_object()) {
                    let id = s(channel, "id");
                    if !id.is_empty() && !s(channel, "name").is_empty() {
                        self.channel_names
                            .borrow_mut()
                            .insert(id, channel_label(channel));
                    }
                }
                if let Some(message) = parse_message(raw, "") {
                    found.push(message);
                }
            }
            let paging = messages.get("paging").unwrap_or(&Value::Null);
            let number = |k: &str, default: u32| {
                paging
                    .get(k)
                    .and_then(Value::as_u64)
                    .map_or(default, |n| u32::try_from(n).unwrap_or(u32::MAX))
            };
            Ok(SearchPage {
                messages: found,
                page: number("page", page),
                pages: number("pages", 1),
            })
        })
    }

    fn thread<'a>(
        &'a self,
        channel: &'a str,
        thread_ts: &'a str,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        Box::pin(async move {
            // Replies come oldest first; the newest `limit` are kept. Slack repeats the thread
            // parent at the top of every page, so repeats are dropped by ts before the cut.
            let raw = self
                .paged(
                    SlackIdentity::Owner,
                    "conversations.replies",
                    json!({ "channel": channel, "ts": thread_ts, "limit": 200 }),
                    "messages",
                    usize::MAX,
                )
                .await?;
            let mut seen = HashSet::new();
            let mut messages: Vec<SlackMessage> = raw
                .iter()
                .filter_map(|m| parse_message(m, channel))
                .filter(|m| seen.insert(m.ts.clone()))
                .collect();
            messages.sort_by(|a, b| compare_ts(&a.ts, &b.ts));
            let keep = limit as usize;
            if messages.len() > keep {
                messages.drain(..messages.len() - keep);
            }
            Ok(messages)
        })
    }

    fn history<'a>(
        &'a self,
        channel: &'a str,
        before_ts: Option<&'a str>,
        limit: u32,
    ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
        Box::pin(async move {
            let limit = limit.clamp(1, 1000);
            let mut args = json!({ "channel": channel, "limit": limit, "inclusive": false });
            if let Some(before) = before_ts.filter(|t| !t.is_empty()) {
                args["latest"] = json!(before);
            }
            let body = self
                .read(Some(SlackIdentity::Owner), "conversations.history", args)
                .await?;
            // History comes newest first.
            let mut messages = SlackWeb::parse_messages(&body, channel);
            messages.truncate(limit as usize);
            messages.reverse();
            Ok(messages)
        })
    }

    fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            if let Some(name) = self.user_names.borrow().get(user_id) {
                return Ok(name.clone());
            }
            let name = match self
                .read(
                    Some(SlackIdentity::Owner),
                    "users.info",
                    json!({ "user": user_id }),
                )
                .await
            {
                Ok(body) => {
                    let name = body.get("user").map(person_name).unwrap_or_default();
                    if name.is_empty() {
                        user_id.to_owned()
                    } else {
                        name
                    }
                }
                // A user that does not exist keeps its id as its name, and is not asked again.
                Err(ApiError::NotFound(_)) => user_id.to_owned(),
                Err(err) => return Err(err),
            };
            self.user_names
                .borrow_mut()
                .insert(user_id.to_owned(), name.clone());
            Ok(name)
        })
    }

    fn channel_name<'a>(&'a self, channel: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            if let Some(name) = self.channel_names.borrow().get(channel) {
                return Ok(name.clone());
            }
            let body = self
                .read(
                    Some(SlackIdentity::Owner),
                    "conversations.info",
                    json!({ "channel": channel }),
                )
                .await?;
            let info = body
                .get("channel")
                .ok_or_else(|| ApiError::Decode("conversations.info: no channel".into()))?;
            let name = channel_label(info);
            self.channel_names
                .borrow_mut()
                .insert(channel.to_owned(), name.clone());
            Ok(name)
        })
    }

    fn permalink<'a>(
        &'a self,
        channel: &'a str,
        ts: &'a str,
    ) -> LocalFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            let body = self
                .read(
                    Some(SlackIdentity::Owner),
                    "chat.getPermalink",
                    json!({ "channel": channel, "message_ts": ts }),
                )
                .await?;
            opt_s(&body, "permalink")
                .ok_or_else(|| ApiError::Decode("chat.getPermalink: no permalink".into()))
        })
    }

    fn socket_url(&self) -> LocalFuture<'_, Result<url::Url, ApiError>> {
        Box::pin(async move {
            let body = self.call(None, "apps.connections.open", json!({})).await?;
            let raw = opt_s(&body, "url")
                .ok_or_else(|| ApiError::Decode("apps.connections.open: no url".into()))?;
            let url = url::Url::parse(&raw)
                .map_err(|e| ApiError::Decode(format!("apps.connections.open: {e}")))?;
            if url.scheme() != "wss" && url.scheme() != "ws" {
                return Err(ApiError::Decode(format!(
                    "apps.connections.open: unexpected scheme {}",
                    url.scheme()
                )));
            }
            Ok(url)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::rc::Rc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn base_url_parses() {
        assert!(url::Url::parse(SLACK_API_BASE).is_ok());
    }

    #[test]
    fn errors_are_classified() {
        assert!(matches!(
            classify_error(200, Some("ratelimited"), Some(7)),
            ApiError::RateLimited { retry_after } if retry_after == Duration::from_secs(7)
        ));
        assert!(matches!(
            classify_error(429, None, None),
            ApiError::RateLimited { .. }
        ));
        for code in [
            "invalid_auth",
            "not_authed",
            "token_revoked",
            "missing_scope",
        ] {
            assert!(matches!(
                classify_error(200, Some(code), None),
                ApiError::Auth(_)
            ));
        }
        assert!(matches!(
            classify_error(200, Some("channel_not_found"), None),
            ApiError::NotFound(_)
        ));
        assert!(matches!(
            classify_error(200, Some("is_archived"), None),
            ApiError::Slack(c) if c == "is_archived"
        ));
        assert!(matches!(
            classify_error(503, None, None),
            ApiError::Http { status: 503, .. }
        ));
    }

    #[test]
    fn messages_parse_from_events_history_and_search() {
        let event = json!({
            "type": "message", "channel": "C1", "user": "U1", "text": "hi <@U2>",
            "ts": "1700000000.000100", "thread_ts": "1699999999.000100", "team": "T1",
            "channel_type": "channel",
        });
        let m = parse_message(&event, "").unwrap();
        assert_eq!(m.channel, "C1");
        assert_eq!(m.thread_ts.as_deref(), Some("1699999999.000100"));
        assert_eq!(m.team.as_deref(), Some("T1"));
        assert_eq!(m.channel_type.as_deref(), Some("channel"));

        let history = json!({ "user": "U1", "text": "x", "ts": "1.2", "bot_id": "B1", "subtype": "bot_message" });
        let m = parse_message(&history, "C9").unwrap();
        assert_eq!(m.channel, "C9");
        assert_eq!(m.bot_id.as_deref(), Some("B1"));

        let search = json!({
            "ts": "1700000100.000100", "user": "U1", "text": "<@U2>",
            "channel": { "id": "D0DM", "name": "U1", "is_im": true },
            "permalink": "https://acme.slack.com/archives/D0DM/p1700000100000100?thread_ts=1700000050.000100&cid=D0DM",
        });
        let m = parse_message(&search, "").unwrap();
        assert_eq!(m.channel, "D0DM");
        assert_eq!(m.thread_ts.as_deref(), Some("1700000050.000100"));
        assert!(m.permalink.is_some());

        let forged = json!({ "ts": "1.2", "channel": "C1", "permalink": "https://evil.example/archives/C1" });
        assert_eq!(parse_message(&forged, "").unwrap().permalink, None);
        assert_eq!(parse_message(&json!({ "text": "no ts" }), "C1"), None);
        assert_eq!(parse_message(&json!({ "ts": "1.2" }), ""), None);
        assert_eq!(parse_message(&json!("text"), "C1"), None);
    }

    #[test]
    fn form_bodies_encode_nested_values_as_json() {
        let body = form_body(&json!({
            "channel": "C1", "text": "a & b \u{2014} c", "unfurl_links": false,
            "blocks": [{ "type": "section" }], "skip": null, "count": 3,
        }));
        let pairs: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(pairs["text"], "a & b - c");
        assert_eq!(pairs["unfurl_links"], "false");
        assert_eq!(pairs["count"], "3");
        assert_eq!(pairs["blocks"], r#"[{"type":"section"}]"#);
        assert!(!pairs.contains_key("skip"));
    }

    /// A canned answer: status, extra headers, body.
    type Answer = (u16, Vec<(&'static str, &'static str)>, String);

    /// One request the fake server saw.
    #[derive(Debug, Clone)]
    struct Seen {
        path: String,
        auth: String,
        form: HashMap<String, String>,
    }

    /// A one-request-per-connection HTTP fake on 127.0.0.1. Each request gets the next canned
    /// answer: (status, extra headers, body).
    async fn fake_slack(answers: Vec<Answer>) -> (url::Url, Rc<RefCell<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base =
            url::Url::parse(&format!("http://{}/api/", listener.local_addr().unwrap())).unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        tokio::task::spawn_local(async move {
            for (status, headers, body) in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, length) = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, length);
                    }
                };
                while buf.len() < head_end + length {
                    let n = socket.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let path = head.split_whitespace().nth(1).unwrap().to_owned();
                let auth = head
                    .lines()
                    .find_map(|l| {
                        l.to_lowercase()
                            .starts_with("authorization:")
                            .then(|| l[14..].trim().to_owned())
                    })
                    .unwrap_or_default();
                let form = url::form_urlencoded::parse(&buf[head_end..head_end + length])
                    .into_owned()
                    .collect();
                log.borrow_mut().push(Seen { path, auth, form });
                let mut reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    reply.push_str(&format!("{k}: {v}\r\n"));
                }
                reply.push_str("\r\n");
                reply.push_str(&body);
                socket.write_all(reply.as_bytes()).await.unwrap();
                socket.shutdown().await.ok();
            }
        });
        (base, seen)
    }

    fn client(base: url::Url) -> SlackWeb {
        SlackWeb::with_base(
            SlackTokens {
                bot: Secret::new("xoxb-bot"),
                app: Secret::new("xapp-app"),
                user: Secret::new("xoxp-user"),
            },
            base,
        )
        .unwrap()
        .without_retry_delay()
    }

    fn ok(body: Value) -> Answer {
        (200, vec![], body.to_string())
    }

    async fn local<F: std::future::Future>(f: F) -> F::Output {
        tokio::task::LocalSet::new().run_until(f).await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn posts_use_the_right_token_and_never_unfurl() {
        local(async {
            let (base, seen) = fake_slack(vec![
                ok(json!({ "ok": true, "channel": "C1", "ts": "1700000000.000100" })),
                ok(json!({ "ok": true })),
            ])
            .await;
            let api = client(base);
            let posted = api
                .post_message(
                    SlackIdentity::Owner,
                    &OutgoingMessage {
                        channel: "C1".into(),
                        thread_ts: Some(String::new()),
                        text: "hi \u{2014} there".into(),
                        blocks: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(posted.ts, "1700000000.000100");
            api.update_message(&posted, "edited", None).await.unwrap();
            let seen = seen.borrow();
            assert_eq!(seen[0].path, "/api/chat.postMessage");
            assert_eq!(seen[0].auth, "Bearer xoxp-user");
            assert_eq!(seen[0].form["unfurl_links"], "false");
            assert_eq!(seen[0].form["unfurl_media"], "false");
            assert_eq!(seen[0].form["text"], "hi - there");
            assert!(!seen[0].form.contains_key("thread_ts"));
            assert_eq!(seen[1].path, "/api/chat.update");
            assert_eq!(seen[1].auth, "Bearer xoxb-bot");
            assert_eq!(seen[1].form["blocks"], "[]");
            assert_eq!(seen[1].form["unfurl_links"], "false");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn posts_are_never_retried_but_reads_are_once() {
        local(async {
            let (base, seen) = fake_slack(vec![
                (502, vec![], "bad gateway".into()),
                (502, vec![], "bad gateway".into()),
                ok(json!({ "ok": true, "permalink": "https://acme.slack.com/archives/C1/p1" })),
            ])
            .await;
            let api = client(base);
            let err = api
                .post_message(
                    SlackIdentity::Bot,
                    &OutgoingMessage {
                        channel: "C1".into(),
                        thread_ts: None,
                        text: "x".into(),
                        blocks: None,
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ApiError::Http { status: 502, ref body } if body == "bad gateway")
            );
            let link = api.permalink("C1", "1.2").await.unwrap();
            assert!(link.ends_with("/p1"));
            assert_eq!(seen.borrow().len(), 3);
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slack_errors_map_to_api_errors() {
        local(async {
            let (base, _) = fake_slack(vec![
                ok(json!({ "ok": false, "error": "invalid_auth" })),
                (429, vec![("retry-after", "120")], "{}".into()),
                ok(json!({ "ok": false, "error": "channel_not_found" })),
                ok(json!({ "unexpected": true })),
            ])
            .await;
            let api = client(base);
            assert!(matches!(
                api.auth_test(SlackIdentity::Bot).await,
                Err(ApiError::Auth(_))
            ));
            // A rate limit longer than the retry limit fails at once.
            assert!(matches!(
                api.channel_name("C1").await,
                Err(ApiError::RateLimited { retry_after }) if retry_after == Duration::from_secs(120)
            ));
            assert!(matches!(
                api.channel_name("C1").await,
                Err(ApiError::NotFound(_))
            ));
            assert!(matches!(api.open_dm("U1").await, Err(ApiError::Decode(_))));
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn names_are_cached() {
        local(async {
            let (base, seen) = fake_slack(vec![
                ok(json!({ "ok": true, "user": { "name": "priya", "profile": { "display_name": "", "real_name": "Priya R" } } })),
                ok(json!({ "ok": true, "channel": { "id": "C1", "name": "dev" } })),
                ok(json!({ "ok": true, "channel": { "id": "D1", "is_im": true } })),
                ok(json!({ "ok": false, "error": "user_not_found" })),
            ])
            .await;
            let api = client(base);
            assert_eq!(api.user_name("U1").await.unwrap(), "Priya R");
            assert_eq!(api.user_name("U1").await.unwrap(), "Priya R");
            assert_eq!(api.channel_name("C1").await.unwrap(), "#dev");
            assert_eq!(api.channel_name("C1").await.unwrap(), "#dev");
            assert_eq!(api.channel_name("D1").await.unwrap(), "");
            assert_eq!(api.user_name("U404").await.unwrap(), "U404");
            assert_eq!(api.user_name("U404").await.unwrap(), "U404");
            assert_eq!(seen.borrow().len(), 4);
            assert_eq!(seen.borrow()[0].form["user"], "U1");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn threads_follow_cursors_and_keep_the_newest() {
        local(async {
            let (base, seen) = fake_slack(vec![
                ok(json!({
                    "ok": true,
                    "messages": [{ "ts": "1.1", "user": "U1", "text": "a" }, { "ts": "1.2", "user": "U1", "text": "b" }],
                    "response_metadata": { "next_cursor": "next" },
                })),
                ok(json!({
                    "ok": true,
                    "messages": [{ "ts": "1.1", "user": "U1", "text": "a" }, { "ts": "1.3", "user": "U1", "text": "c" }],
                    "response_metadata": { "next_cursor": "" },
                })),
                ok(json!({
                    "ok": true,
                    "messages": [{ "ts": "2.3", "text": "new" }, { "ts": "2.2", "text": "mid" }, { "ts": "2.1", "text": "old" }],
                })),
            ])
            .await;
            let api = client(base);
            let thread = api.thread("C1", "1.1", 2).await.unwrap();
            let ts: Vec<_> = thread.iter().map(|m| m.ts.as_str()).collect();
            assert_eq!(ts, ["1.2", "1.3"]);
            assert_eq!(thread[0].channel, "C1");
            let history = api.history("C1", Some("3.0"), 2).await.unwrap();
            let ts: Vec<_> = history.iter().map(|m| m.ts.as_str()).collect();
            assert_eq!(ts, ["2.2", "2.3"]);
            let seen = seen.borrow();
            assert_eq!(seen[1].form["cursor"], "next");
            assert_eq!(seen[2].form["latest"], "3.0");
            assert_eq!(seen[2].form["inclusive"], "false");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn search_pages_and_learns_channel_names() {
        local(async {
            let (base, seen) = fake_slack(vec![ok(json!({
                "ok": true,
                "messages": {
                    "matches": [{
                        "ts": "1700000100.000100", "user": "U1", "text": "<@U2>",
                        "channel": { "id": "C1", "name": "dev" },
                        "permalink": "https://acme.slack.com/archives/C1/p1700000100000100",
                    }],
                    "paging": { "page": 1, "pages": 4 },
                },
            }))])
            .await;
            let api = client(base);
            let page = api
                .search_messages("<@U2> after:2023-11-12", 1)
                .await
                .unwrap();
            assert_eq!(page.pages, 4);
            assert_eq!(page.messages.len(), 1);
            assert_eq!(page.messages[0].channel, "C1");
            // Served from the cache: the fake has no more answers.
            assert_eq!(api.channel_name("C1").await.unwrap(), "#dev");
            let seen = seen.borrow();
            assert_eq!(seen[0].form["sort"], "timestamp");
            assert_eq!(seen[0].form["sort_dir"], "desc");
            assert_eq!(seen[0].auth, "Bearer xoxp-user");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lists_fill_the_caches() {
        local(async {
            let (base, _) = fake_slack(vec![
                ok(json!({
                    "ok": true,
                    "members": [
                        { "id": "U1", "name": "priya", "profile": { "display_name": "Pri", "real_name": "Priya R" } },
                        { "id": "USLACKBOT", "name": "slackbot" },
                        { "id": "U3", "name": "gone", "deleted": true },
                    ],
                })),
                ok(json!({
                    "ok": true,
                    "channels": [{ "id": "C1", "name": "dev", "is_private": true }],
                })),
            ])
            .await;
            let api = client(base);
            let users = api.users_list().await.unwrap();
            assert_eq!(users.len(), 3);
            assert!(users[1].is_bot);
            assert!(users[2].deleted);
            assert_eq!(users[0].shown_name(), "Pri");
            let channels = api.conversations_list().await.unwrap();
            assert!(channels[0].is_private);
            assert_eq!(api.user_name("U1").await.unwrap(), "Pri");
            assert_eq!(api.channel_name("C1").await.unwrap(), "#dev");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn socket_urls_use_the_app_token() {
        local(async {
            let (base, seen) = fake_slack(vec![
                ok(json!({ "ok": true, "url": "wss://wss.slack.com/link/?ticket=1" })),
                ok(json!({ "ok": true, "url": "https://not-a-socket" })),
            ])
            .await;
            let api = client(base);
            assert_eq!(api.socket_url().await.unwrap().scheme(), "wss");
            assert!(api.socket_url().await.is_err());
            assert_eq!(seen.borrow()[0].auth, "Bearer xapp-app");
            assert_eq!(seen.borrow()[0].path, "/api/apps.connections.open");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn token_scopes_come_from_the_auth_test_header() {
        local(async {
            let (base, seen) = fake_slack(vec![
                (
                    200,
                    vec![("x-oauth-scopes", "search:read, users:read,chat:write")],
                    json!({ "ok": true }).to_string(),
                ),
                ok(json!({ "ok": false, "error": "invalid_auth" })),
            ])
            .await;
            let api = client(base);
            assert_eq!(
                api.token_scopes(SlackIdentity::Owner).await.unwrap(),
                vec!["search:read", "users:read", "chat:write"]
            );
            assert!(matches!(
                api.token_scopes(SlackIdentity::Owner).await,
                Err(ApiError::Auth(_))
            ));
            assert_eq!(seen.borrow()[0].auth, "Bearer xoxp-user");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn views_open_with_the_bot_token() {
        local(async {
            let (base, seen) = fake_slack(vec![ok(json!({ "ok": true }))]).await;
            let api = client(base);
            api.open_view("trig", &json!({ "type": "modal" }))
                .await
                .unwrap();
            let seen = seen.borrow();
            assert_eq!(seen[0].form["trigger_id"], "trig");
            assert_eq!(seen[0].form["view"], r#"{"type":"modal"}"#);
            assert_eq!(seen[0].auth, "Bearer xoxb-bot");
        })
        .await;
    }
}
