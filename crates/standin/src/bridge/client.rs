//! `standin mcp-read`: a stdio MCP server that forwards tool calls to the daemon.
//!
//! Owner: the harness and bridge engineer.
//! Implements no trait. It holds no tokens and reads only `SOCKET_ENV` and `TOKEN_ENV`.
//!
//! Protocol: JSON-RPC 2.0, one message per line on stdin and stdout.
//! - `initialize`: answer with the protocol version the client asked for (or `PROTOCOL_VERSION`),
//!   `capabilities: {"tools": {}}`, and `serverInfo` with name `standin`.
//! - `notifications/initialized` and other notifications: no answer.
//! - `tools/list`: `bridge::tool_definitions()`.
//! - `tools/call`: build a `ReadRequest` with `bridge::request_from_call`, send it over the socket
//!   with the token, and answer with one text content item, or `isError: true` with the message.
//!   An unknown tool name is a JSON-RPC error -32602, as MCP asks.
//! - `ping`: empty result.
//! - Unknown methods: JSON-RPC error -32601. Unparseable lines: error -32700 with a null id.
//!   A line that is JSON but not a request object: error -32600.
//! - Nothing but protocol messages is ever written to stdout; logs go to stderr.
//! - When the daemon socket is gone, every call answers with a tool error saying so, and the process
//!   keeps running until stdin closes.
//! - Calls are served concurrently, because Claude may issue several tool calls at once. Replies
//!   carry their request id, so their order on stdout does not matter.

use std::os::fd::AsFd as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;

use super::{
    BridgeReply, BridgeRequest, CappedLine, MAX_RESULT_BYTES, SERVER_NAME, SOCKET_ENV, TOKEN_ENV,
    read_capped_line, request_from_call, tool_definitions,
};
use crate::model::{BridgeTool, ReadResponse};
use crate::traits::LocalFuture;

/// The MCP protocol version sent when the client does not name one.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// The longest JSON-RPC message accepted on stdin.
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// The longest reply accepted from the daemon. Results are cut to `MAX_RESULT_BYTES` before JSON
/// escaping, which can make them several times longer.
const MAX_REPLY_BYTES: usize = 16 * MAX_RESULT_BYTES;
/// Connecting to the daemon socket gives up after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// One call, including the daemon's API requests, gives up after this long.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// JSON-RPC error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Where to forward calls, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSettings {
    pub socket: PathBuf,
    pub token: String,
}

impl ClientSettings {
    /// Reads `SOCKET_ENV` and `TOKEN_ENV`. Fails when either is missing.
    pub fn from_env() -> anyhow::Result<ClientSettings> {
        ClientSettings::from_lookup(|key| std::env::var_os(key))
    }

    /// The same, from any variable lookup, so tests need not touch the process environment.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> anyhow::Result<ClientSettings> {
        let socket = lookup(SOCKET_ENV)
            .filter(|v| !v.is_empty())
            .with_context(|| format!("{SOCKET_ENV} is not set; standin starts mcp-read itself"))?;
        let token = lookup(TOKEN_ENV)
            .filter(|v| !v.is_empty())
            .with_context(|| format!("{TOKEN_ENV} is not set; standin starts mcp-read itself"))?
            .into_string()
            .map_err(|_| anyhow::anyhow!("{TOKEN_ENV} is not valid text"))?;
        Ok(ClientSettings {
            socket: PathBuf::from(socket),
            token,
        })
    }
}

/// Something that forwards one `BridgeRequest` and returns the `BridgeReply`. The real one talks
/// to the Unix socket; tests use a closure.
pub trait Forward {
    fn forward<'a>(
        &'a self,
        request: &'a super::BridgeRequest,
    ) -> crate::traits::LocalFuture<'a, anyhow::Result<super::BridgeReply>>;
}

impl<F> Forward for F
where
    F: Fn(&BridgeRequest) -> anyhow::Result<BridgeReply>,
{
    fn forward<'a>(
        &'a self,
        request: &'a BridgeRequest,
    ) -> LocalFuture<'a, anyhow::Result<BridgeReply>> {
        Box::pin(async move { self(request) })
    }
}

/// Forwards over the daemon's Unix socket. Each call opens its own connection, so a daemon
/// restart between calls does no harm and calls made at the same time do not wait on each other.
pub struct SocketForward {
    pub settings: ClientSettings,
}

impl SocketForward {
    async fn exchange(&self, request: &BridgeRequest) -> anyhow::Result<BridgeReply> {
        let stream =
            tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.settings.socket))
                .await
                .context("timed out connecting")?
                .context("could not connect")?;
        let (read, mut write) = stream.into_split();
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        write.write_all(&line).await.context("could not send")?;
        let mut reader = BufReader::new(read);
        match read_capped_line(&mut reader, MAX_REPLY_BYTES)
            .await
            .context("could not read the reply")?
        {
            CappedLine::Line(reply) => {
                serde_json::from_str(&reply).context("the reply is not valid")
            }
            CappedLine::TooLong => anyhow::bail!("the reply was too long"),
            CappedLine::Eof => anyhow::bail!("the daemon closed the connection without a reply"),
        }
    }
}

impl Forward for SocketForward {
    fn forward<'a>(
        &'a self,
        request: &'a super::BridgeRequest,
    ) -> crate::traits::LocalFuture<'a, anyhow::Result<super::BridgeReply>> {
        Box::pin(async move {
            tokio::time::timeout(CALL_TIMEOUT, self.exchange(request))
                .await
                .context("the call timed out")?
        })
    }
}

fn response(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn error(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

fn tool_text(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// The text the model sees for a successful read: the evidence id to cite, then the result.
fn render_response(response: &ReadResponse) -> String {
    let mut text = format!(
        "call_id: {} (cite it in evidence for claims based on this result)\n",
        response.call_id
    );
    if !response.urls.is_empty() {
        text.push_str(&format!("sources: {}\n", response.urls.join(" ")));
    }
    if response.truncated {
        text.push_str(&format!(
            "note: the result was cut to {MAX_RESULT_BYTES} bytes; narrow the request for more\n"
        ));
    }
    text.push('\n');
    text.push_str(&response.text);
    text
}

async fn call_tool(params: &Value, token: &str, forward: &dyn Forward) -> Result<Value, String> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let Some(tool) = BridgeTool::from_name(name) else {
        return Err(format!(
            "unknown tool \"{}\"",
            name.chars().take(80).collect::<String>()
        ));
    };
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let request = match request_from_call(tool, &args) {
        Ok(request) => request,
        Err(why) => return Ok(tool_text(why, true)),
    };
    let request = BridgeRequest {
        token: token.to_owned(),
        request,
    };
    Ok(match forward.forward(&request).await {
        Ok(BridgeReply::Ok { response }) => tool_text(render_response(&response), false),
        Ok(BridgeReply::Error { message }) => tool_text(message, true),
        Err(err) => {
            eprintln!("standin mcp-read: {err:#}");
            tool_text(
                format!("the standin daemon could not be reached: {err:#}"),
                true,
            )
        }
    })
}

/// Handles one JSON-RPC line and returns the line to write, or `None` for notifications.
pub async fn handle_message(line: &str, token: &str, forward: &dyn Forward) -> Option<String> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(_) => return Some(error(&Value::Null, PARSE_ERROR, "parse error")),
    };
    let Some(object) = message.as_object() else {
        return Some(error(&Value::Null, INVALID_REQUEST, "invalid request"));
    };
    let method = object.get("method").and_then(Value::as_str);
    let Some(id) = object.get("id") else {
        // A notification, or a response to something we never send: no answer either way.
        return None;
    };
    let Some(method) = method else {
        // A response from the client carries an id but no method. Nothing to answer.
        if object.contains_key("result") || object.contains_key("error") {
            return None;
        }
        return Some(error(id, INVALID_REQUEST, "invalid request: no method"));
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            response(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Read-only access to Slack and GitLab as the owner sees them. \
                        Every result starts with a call_id; cite it as evidence.",
                }),
            )
        }
        "ping" => response(id, json!({})),
        "tools/list" => response(id, json!({ "tools": tool_definitions() })),
        "tools/call" => match call_tool(&params, token, forward).await {
            Ok(result) => response(id, result),
            Err(why) => error(id, INVALID_PARAMS, &why),
        },
        _ => error(id, METHOD_NOT_FOUND, "method not found"),
    })
}

/// Runs the stdio loop until stdin closes. Entry point of `standin mcp-read`.
pub async fn run() -> anyhow::Result<()> {
    let settings = ClientSettings::from_env()?;
    let token = settings.token.clone();
    let forward = SocketForward { settings };
    // The crate builds tokio without `io-std`, so stdin and stdout are duplicated descriptors
    // wrapped as tokio files. Their reads and writes run on the blocking pool.
    let stdin = tokio::fs::File::from_std(std::fs::File::from(
        std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .context("stdin")?,
    ));
    let stdout = tokio::fs::File::from_std(std::fs::File::from(
        std::io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .context("stdout")?,
    ));
    serve_stdio(stdin, stdout, &token, &forward).await
}

/// The loop behind `run`, over any input and output, so tests can drive it.
pub async fn serve_stdio<R, W>(
    input: R,
    mut output: W,
    token: &str,
    forward: &dyn Forward,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    // The lines are a stream, so a line half read when a reply wins the `select!` stays in the
    // stream's state. A fresh `read_capped_line` future per loop would drop the bytes it had
    // already taken from the reader, and the rest of the message would arrive as a broken line.
    let lines = futures_util::stream::unfold(BufReader::new(input), |mut reader| async move {
        let line = read_capped_line(&mut reader, MAX_MESSAGE_BYTES).await;
        Some((line, reader))
    });
    let mut lines = std::pin::pin!(lines);
    let mut pending = FuturesUnordered::new();
    let mut open = true;
    while open || !pending.is_empty() {
        tokio::select! {
            Some(line) = lines.next(), if open => match line {
                Ok(CappedLine::Line(line)) => {
                    pending.push(async move { handle_message(&line, token, forward).await });
                }
                Ok(CappedLine::TooLong) => {
                    eprintln!("standin mcp-read: dropped a message over {MAX_MESSAGE_BYTES} bytes");
                    let reply = error(&Value::Null, INVALID_REQUEST, "message too long");
                    write_message(&mut output, &reply).await?;
                }
                Ok(CappedLine::Eof) | Err(_) => open = false,
            },
            Some(reply) = pending.next(), if !pending.is_empty() => {
                if let Some(reply) = reply {
                    write_message(&mut output, &reply).await?;
                }
            }
        }
    }
    Ok(())
}

async fn write_message<W: tokio::io::AsyncWrite + Unpin>(
    output: &mut W,
    message: &str,
) -> anyhow::Result<()> {
    output.write_all(message.as_bytes()).await?;
    output.write_all(b"\n").await?;
    output.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::model::ReadRequest;

    #[test]
    fn protocol_version_is_set() {
        assert!(!PROTOCOL_VERSION.is_empty());
    }

    fn ok_reply(request: &BridgeRequest) -> anyhow::Result<BridgeReply> {
        Ok(BridgeReply::Ok {
            response: ReadResponse {
                call_id: 7,
                text: format!("read {:?}", request.request.tool()),
                truncated: true,
                urls: vec!["https://slack.example/p1".into()],
            },
        })
    }

    async fn ask(line: &str) -> Value {
        let reply = handle_message(line, "tok", &ok_reply).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    #[test]
    fn settings_come_from_the_two_variables() {
        let settings = ClientSettings::from_lookup(|key| match key {
            SOCKET_ENV => Some("/s/bridge.sock".into()),
            TOKEN_ENV => Some("t1".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(settings.socket, PathBuf::from("/s/bridge.sock"));
        assert_eq!(settings.token, "t1");
        let missing = ClientSettings::from_lookup(|key| match key {
            SOCKET_ENV => Some("/s".into()),
            TOKEN_ENV => Some("".into()),
            _ => None,
        });
        assert!(missing.unwrap_err().to_string().contains(TOKEN_ENV));
        assert!(ClientSettings::from_lookup(|_| None).is_err());
    }

    #[tokio::test]
    async fn initialize_echoes_the_client_version() {
        let reply = ask(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#).await;
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(reply["result"]["serverInfo"]["name"], "standin");
        assert!(reply["result"]["capabilities"]["tools"].is_object());

        let reply = ask(r#"{"jsonrpc":"2.0","id":"a","method":"initialize"}"#).await;
        assert_eq!(reply["id"], "a");
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn notifications_and_client_responses_get_no_answer() {
        for line in [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            r#"{"jsonrpc":"2.0","id":5,"result":{}}"#,
            "",
            "   ",
        ] {
            assert_eq!(handle_message(line, "tok", &ok_reply).await, None, "{line}");
        }
    }

    #[tokio::test]
    async fn ping_list_and_unknown_methods() {
        let reply = ask(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
        assert_eq!(reply["result"], json!({}));

        let reply = ask(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#).await;
        let tools = reply["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), BridgeTool::ALL.len());
        assert!(tools[0]["inputSchema"].is_object());

        let reply = ask(r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#).await;
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(reply["id"], 4);
    }

    #[tokio::test]
    async fn bad_lines_get_protocol_errors() {
        let reply = ask("{not json").await;
        assert_eq!(reply["error"]["code"], PARSE_ERROR);
        assert!(reply["id"].is_null());
        let reply = ask("[1,2]").await;
        assert_eq!(reply["error"]["code"], INVALID_REQUEST);
        let reply = ask(r#"{"jsonrpc":"2.0","id":9}"#).await;
        assert_eq!(reply["error"]["code"], INVALID_REQUEST);
        assert_eq!(reply["id"], 9);
    }

    #[tokio::test]
    async fn a_call_is_forwarded_with_the_token() {
        let seen: RefCell<Vec<BridgeRequest>> = RefCell::new(Vec::new());
        let forward = |request: &BridgeRequest| {
            seen.borrow_mut().push(request.clone());
            ok_reply(request)
        };
        let line = r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"slack_thread","arguments":{"channel":"C01","thread_ts":"1.2"}}}"#;
        let reply: Value =
            serde_json::from_str(&handle_message(line, "tok", &forward).await.unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("call_id: 7"), "{text}");
        assert!(text.contains("https://slack.example/p1"));
        assert!(text.contains("cut to"));
        assert!(text.contains("read SlackThread"));
        assert_eq!(
            seen.borrow().as_slice(),
            [BridgeRequest {
                token: "tok".into(),
                request: ReadRequest::SlackThread {
                    channel: "C01".into(),
                    thread_ts: "1.2".into()
                }
            }]
        );
    }

    #[tokio::test]
    async fn bad_arguments_and_daemon_errors_are_tool_errors() {
        let never =
            |_: &BridgeRequest| -> anyhow::Result<BridgeReply> { panic!("must not be forwarded") };
        let line = r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"slack_thread","arguments":{"channel":"general"}}}"#;
        let reply: Value =
            serde_json::from_str(&handle_message(line, "tok", &never).await.unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], true);

        let refused = |_: &BridgeRequest| {
            Ok(BridgeReply::Error {
                message: "refused: project x is outside".into(),
            })
        };
        let line = r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"gitlab_mr","arguments":{"project":"x/y","iid":1}}}"#;
        let reply: Value =
            serde_json::from_str(&handle_message(line, "tok", &refused).await.unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(
            reply["result"]["content"][0]["text"],
            "refused: project x is outside"
        );

        let down = |_: &BridgeRequest| -> anyhow::Result<BridgeReply> {
            anyhow::bail!("could not connect")
        };
        let reply: Value =
            serde_json::from_str(&handle_message(line, "tok", &down).await.unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("could not be reached")
        );
    }

    #[tokio::test]
    async fn unknown_tools_are_invalid_params() {
        let line = r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"slack_post","arguments":{}}}"#;
        let reply = ask(line).await;
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
        assert_eq!(reply["id"], 13);
    }

    #[tokio::test]
    async fn a_missing_socket_is_a_tool_error_and_the_bridge_keeps_going() {
        let dir = tempfile::tempdir().unwrap();
        let forward = SocketForward {
            settings: ClientSettings {
                socket: dir.path().join("gone.sock"),
                token: "tok".into(),
            },
        };
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slack_search","arguments":{"query":"x"}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        ]
        .join("\n");
        let mut output = Vec::new();
        serve_stdio(input.as_bytes(), &mut output, "tok", &forward)
            .await
            .unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 2);
        let call = replies.iter().find(|r| r["id"] == 1).unwrap();
        assert_eq!(call["result"]["isError"], true);
        assert!(replies.iter().any(|r| r["id"] == 2));
    }

    /// Answers after a short wait, like a real read over the socket.
    struct SlowForward;

    impl Forward for SlowForward {
        fn forward<'a>(
            &'a self,
            request: &'a BridgeRequest,
        ) -> crate::traits::LocalFuture<'a, anyhow::Result<BridgeReply>> {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ok_reply(request)
            })
        }
    }

    #[tokio::test]
    async fn a_reply_during_a_partial_read_keeps_the_message_whole() {
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slack_search","arguments":{"query":"x"}}}"#;
        let ping = format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"ping","params":{{"pad":"{}"}}}}"#,
            "y".repeat(2000)
        );
        let (head, rest) = ping.split_at(1000);
        let feed = async {
            writer
                .write_all(format!("{call}\n{head}").as_bytes())
                .await
                .unwrap();
            // The tool call finishes while the ping is only half here.
            tokio::time::sleep(Duration::from_millis(200)).await;
            writer
                .write_all(format!("{rest}\n").as_bytes())
                .await
                .unwrap();
            drop(writer);
        };
        let mut output = Vec::new();
        let (_, served) = tokio::join!(feed, serve_stdio(reader, &mut output, "tok", &SlowForward));
        served.unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
        assert_eq!(ids, [&json!(1), &json!(2)], "{replies:?}");
        assert!(
            replies.iter().all(|r| r.get("error").is_none()),
            "{replies:?}"
        );
    }

    #[tokio::test]
    async fn the_stdio_loop_answers_everything_but_notifications() {
        let input = [
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            "garbage",
        ]
        .join("\n");
        let mut output = Vec::new();
        serve_stdio(input.as_bytes(), &mut output, "tok", &ok_reply)
            .await
            .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.lines().count(), 3);
        // Every line on stdout is a JSON-RPC message.
        for line in text.lines() {
            let value: Value = serde_json::from_str(line).unwrap();
            assert_eq!(value["jsonrpc"], "2.0");
        }
    }
}
