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
//! - `ping`: empty result.
//! - Unknown methods: JSON-RPC error -32601. Unparseable lines: error -32700 with a null id.
//! - Nothing but protocol messages is ever written to stdout; logs go to stderr.
//! - When the daemon socket is gone, every call answers with a tool error saying so, and the process
//!   keeps running until stdin closes.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::path::PathBuf;

/// The MCP protocol version sent when the client does not name one.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Where to forward calls, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSettings {
    pub socket: PathBuf,
    pub token: String,
}

impl ClientSettings {
    /// Reads `SOCKET_ENV` and `TOKEN_ENV`. Fails when either is missing.
    pub fn from_env() -> anyhow::Result<ClientSettings> {
        todo!()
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

/// Forwards over the daemon's Unix socket, reconnecting per call when the connection dropped.
pub struct SocketForward {
    pub settings: ClientSettings,
}

impl Forward for SocketForward {
    fn forward<'a>(
        &'a self,
        request: &'a super::BridgeRequest,
    ) -> crate::traits::LocalFuture<'a, anyhow::Result<super::BridgeReply>> {
        todo!()
    }
}

/// Handles one JSON-RPC line and returns the line to write, or `None` for notifications.
pub async fn handle_message(line: &str, token: &str, forward: &dyn Forward) -> Option<String> {
    todo!()
}

/// Runs the stdio loop until stdin closes. Entry point of `standin mcp-read`.
pub async fn run() -> anyhow::Result<()> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_is_set() {
        assert!(!PROTOCOL_VERSION.is_empty());
    }
}
