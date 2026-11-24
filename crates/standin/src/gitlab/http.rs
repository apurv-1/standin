//! The HTTP layer under the GitLab client.
//!
//! `GitlabClient` talks to GitLab only through the `Transport` trait in this file.
//! Production uses `ReqwestTransport`. Tests use a fake that records requests and returns canned
//! responses, so no test opens a socket.
//!
//! This file also turns HTTP statuses into `ApiError` values. Error bodies reach logs and the
//! owner, so they are cut short and the token is removed from them first.

use std::time::Duration;

use crate::secrets::Secret;
use crate::traits::{ApiError, LocalFuture};

/// Every request gives up after this long.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Error bodies are cut to this many characters before they go into an `ApiError`.
pub const ERROR_BODY_CHARS: usize = 200;

/// How long to wait after a 429 that did not say how long.
pub const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }
}

/// How much of a response body to keep.
///
/// Job logs and repository files can be many megabytes. Reading them with a limit keeps memory
/// flat, because the transport drops what it does not keep while the body streams in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyLimit {
    /// Keep the whole body.
    All,
    /// Keep only the first `n` bytes.
    Head(usize),
    /// Keep only the last `n` bytes.
    Tail(usize),
}

/// One request. `url` is complete, with the query string already encoded.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: url::Url,
    /// A JSON body, sent with `Content-Type: application/json`.
    pub json: Option<serde_json::Value>,
    pub limit: BodyLimit,
}

/// One response, with the body cut to the request's `BodyLimit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// The `x-next-page` header, empty when absent.
    pub next_page: String,
    /// The `Retry-After` header in seconds, when present and numeric.
    pub retry_after: Option<u64>,
    pub body: Vec<u8>,
    /// True when the body was longer than the limit and part of it was dropped.
    pub truncated: bool,
}

/// Sends one request and returns the status and body. It does not judge the status; that is
/// `check_status`. A transport error means no HTTP response arrived at all.
pub trait Transport {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, ApiError>>;
}

/// The real transport over reqwest, with the token in the `PRIVATE-TOKEN` header.
pub struct ReqwestTransport {
    http: reqwest::Client,
    token: Secret,
}

impl ReqwestTransport {
    pub fn new(token: Secret) -> Result<ReqwestTransport, ApiError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("standin/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| ApiError::Network(format!("could not build the HTTP client: {err}")))?;
        Ok(ReqwestTransport { http, token })
    }
}

impl Transport for ReqwestTransport {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, ApiError>> {
        Box::pin(async move {
            let method = match request.method {
                Method::Get => reqwest::Method::GET,
                Method::Post => reqwest::Method::POST,
            };
            let mut builder = self
                .http
                .request(method, request.url.clone())
                .header("PRIVATE-TOKEN", self.token.expose());
            if let Some(json) = &request.json {
                builder = builder.json(json);
            }
            let mut response = builder.send().await.map_err(network_error)?;
            let status = response.status().as_u16();
            let headers = response.headers();
            let next_page = headers
                .get("x-next-page")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .trim()
                .to_owned();
            let retry_after = headers
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok());
            let mut body = LimitedBody::new(request.limit);
            while let Some(chunk) = response.chunk().await.map_err(network_error)? {
                body.push(&chunk);
            }
            let (body, truncated) = body.finish();
            Ok(HttpResponse {
                status,
                next_page,
                retry_after,
                body,
                truncated,
            })
        })
    }
}

/// reqwest errors name the URL but never the headers, and the token travels only in a header, so
/// the text carries no secret.
fn network_error(err: reqwest::Error) -> ApiError {
    ApiError::Network(err.to_string())
}

/// Collects a streamed body while keeping only what the `BodyLimit` asks for.
#[derive(Debug)]
pub struct LimitedBody {
    limit: BodyLimit,
    data: Vec<u8>,
    truncated: bool,
}

impl LimitedBody {
    pub fn new(limit: BodyLimit) -> LimitedBody {
        LimitedBody {
            limit,
            data: Vec::new(),
            truncated: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        match self.limit {
            BodyLimit::All => self.data.extend_from_slice(chunk),
            BodyLimit::Head(max) => {
                let room = max.saturating_sub(self.data.len());
                if chunk.len() > room {
                    self.truncated = true;
                }
                self.data.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            BodyLimit::Tail(max) => {
                self.data.extend_from_slice(chunk);
                // Compact only when the buffer is twice the limit, so the copy cost stays linear.
                if self.data.len() > max.saturating_mul(2).max(1) {
                    let cut = self.data.len() - max;
                    self.data.drain(..cut);
                    self.truncated = true;
                }
            }
        }
    }

    pub fn finish(mut self) -> (Vec<u8>, bool) {
        if let BodyLimit::Tail(max) = self.limit
            && self.data.len() > max
        {
            let cut = self.data.len() - max;
            self.data.drain(..cut);
            self.truncated = true;
        }
        (self.data, self.truncated)
    }
}

/// Turns a non-success status into the matching `ApiError`. `what` names the call for the error
/// text, for example "GET /todos".
pub fn check_status(response: &HttpResponse, what: &str, token: &Secret) -> Result<(), ApiError> {
    let status = response.status;
    if (200..300).contains(&status) {
        return Ok(());
    }
    let excerpt = error_excerpt(&response.body, token);
    let detail = if excerpt.is_empty() {
        format!("{what} answered {status}")
    } else {
        format!("{what} answered {status}: {excerpt}")
    };
    Err(match status {
        401 | 403 => ApiError::Auth(detail),
        404 => ApiError::NotFound(detail),
        429 => ApiError::RateLimited {
            retry_after: response
                .retry_after
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_RETRY_AFTER),
        },
        _ => ApiError::Http {
            status,
            body: format!("{what}: {excerpt}"),
        },
    })
}

/// The start of an error body, safe to log: the token is replaced, whitespace is collapsed, and
/// the text is cut to `ERROR_BODY_CHARS` characters.
pub fn error_excerpt(body: &[u8], token: &Secret) -> String {
    let text = String::from_utf8_lossy(body);
    let secret = token.expose();
    let text = if secret.is_empty() {
        text.into_owned()
    } else {
        text.replace(secret, "[redacted]")
    };
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(ERROR_BODY_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            next_page: String::new(),
            retry_after: None,
            body: body.as_bytes().to_vec(),
            truncated: false,
        }
    }

    #[test]
    fn statuses_map_to_api_errors() {
        let token = Secret::new("glpat-secret");
        assert!(check_status(&response(200, ""), "GET /x", &token).is_ok());
        assert!(check_status(&response(204, ""), "GET /x", &token).is_ok());
        assert!(matches!(
            check_status(&response(401, "no"), "GET /x", &token),
            Err(ApiError::Auth(_))
        ));
        assert!(matches!(
            check_status(&response(403, "no"), "GET /x", &token),
            Err(ApiError::Auth(_))
        ));
        assert!(matches!(
            check_status(&response(404, "gone"), "GET /x", &token),
            Err(ApiError::NotFound(_))
        ));
        let mut limited = response(429, "slow down");
        limited.retry_after = Some(7);
        match check_status(&limited, "GET /x", &token) {
            Err(ApiError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(7))
            }
            other => panic!("unexpected {other:?}"),
        }
        match check_status(&response(429, ""), "GET /x", &token) {
            Err(ApiError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, DEFAULT_RETRY_AFTER)
            }
            other => panic!("unexpected {other:?}"),
        }
        match check_status(&response(502, "bad gateway"), "GET /x", &token) {
            Err(err @ ApiError::Http { status: 502, .. }) => assert!(err.is_transient()),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn error_bodies_are_redacted_collapsed_and_cut() {
        let token = Secret::new("glpat-secret");
        let body = format!("echo glpat-secret\n\n  and   more {}", "x".repeat(500));
        let excerpt = error_excerpt(body.as_bytes(), &token);
        assert!(!excerpt.contains("glpat-secret"));
        assert!(excerpt.starts_with("echo [redacted] and more x"));
        assert_eq!(excerpt.chars().count(), ERROR_BODY_CHARS);
        match check_status(&response(500, &body), "GET /x", &token) {
            Err(ApiError::Http { body, .. }) => assert!(!body.contains("glpat-secret")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn error_excerpt_survives_bad_utf8_and_empty_tokens() {
        let excerpt = error_excerpt(&[0xff, b'o', b'k'], &Secret::new(""));
        assert_eq!(excerpt, "\u{fffd}ok");
    }

    #[test]
    fn limited_body_keeps_the_whole_body_by_default() {
        let mut body = LimitedBody::new(BodyLimit::All);
        body.push(b"abc");
        body.push(b"def");
        assert_eq!(body.finish(), (b"abcdef".to_vec(), false));
    }

    #[test]
    fn limited_body_keeps_the_head() {
        let mut body = LimitedBody::new(BodyLimit::Head(4));
        body.push(b"ab");
        body.push(b"cdef");
        body.push(b"gh");
        assert_eq!(body.finish(), (b"abcd".to_vec(), true));

        let mut exact = LimitedBody::new(BodyLimit::Head(4));
        exact.push(b"abcd");
        assert_eq!(exact.finish(), (b"abcd".to_vec(), false));
    }

    #[test]
    fn limited_body_keeps_the_tail() {
        let mut body = LimitedBody::new(BodyLimit::Tail(4));
        for chunk in [b"ab".as_slice(), b"cdef", b"ghij", b"k"] {
            body.push(chunk);
        }
        assert_eq!(body.finish(), (b"hijk".to_vec(), true));

        let mut short = LimitedBody::new(BodyLimit::Tail(10));
        short.push(b"abc");
        assert_eq!(short.finish(), (b"abc".to_vec(), false));

        let mut zero = LimitedBody::new(BodyLimit::Tail(0));
        zero.push(b"abc");
        assert_eq!(zero.finish(), (Vec::new(), true));
    }
}
