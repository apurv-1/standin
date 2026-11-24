//! The read-only bridge between research lane runs and the daemon.
//!
//! Owner: the harness and bridge engineer.
//!
//! Shape:
//! ```text
//! claude -p (research lane) --stdio MCP--> standin mcp-read --Unix socket--> daemon ReadTable
//! ```
//! - `client.rs` is the `standin mcp-read` process: a stdio MCP server that holds no tokens and
//!   forwards each tool call over the Unix socket.
//! - `server.rs` is the daemon side: it listens on the socket, checks the run token, and serves
//!   calls from `DaemonReadTable`, which implements `traits::ReadTable` and keeps the evidence
//!   ledger.
//!
//! Wire protocol on the socket: one JSON object per line. The client sends `BridgeRequest`, the
//! server answers with one `BridgeReply`. One connection may carry many calls in sequence.

#![allow(unused_variables)] // Stubs: remove once implemented.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{BridgeTool, ReadRequest, ReadResponse};

pub mod client;
pub mod server;

/// The MCP server name. Tools appear to Claude as `mcp__standin__<tool>`.
pub const SERVER_NAME: &str = "standin";
/// Environment variable with the socket path, set in the MCP config for the bridge process.
pub const SOCKET_ENV: &str = "STANDIN_BRIDGE_SOCKET";
/// Environment variable with the run token, set in the MCP config for the bridge process.
pub const TOKEN_ENV: &str = "STANDIN_BRIDGE_TOKEN";
/// A line on the socket longer than this is refused.
pub const MAX_LINE_BYTES: usize = 64 * 1024;
/// Tool results are cut to this many bytes before they go back to the model.
pub const MAX_RESULT_BYTES: usize = 48 * 1024;

/// One call from the bridge process to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeRequest {
    /// The run token from `ReadTable::open_run`.
    pub token: String,
    pub request: ReadRequest,
}

/// The daemon's answer to one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BridgeReply {
    Ok {
        response: ReadResponse,
    },
    /// The error text goes back to the model as a tool error.
    Error {
        message: String,
    },
}

/// An MCP tool definition for `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: serde_json::Value,
}

/// The tool definitions the bridge lists, one per `BridgeTool`, with JSON Schemas that match the
/// `ReadRequest` arguments.
pub fn tool_definitions() -> Vec<McpTool> {
    todo!()
}

/// Builds a `ReadRequest` from an MCP `tools/call` name and arguments.
pub fn request_from_call(
    tool: BridgeTool,
    args: &serde_json::Value,
) -> Result<ReadRequest, String> {
    todo!()
}

/// The `--mcp-config` JSON for one research lane run: starts `<exe> mcp-read` with the socket path
/// and run token in its environment and nothing else.
pub fn mcp_config(exe: &Path, socket: &Path, token: &str) -> serde_json::Value {
    serde_json::json!({
        "mcpServers": {
            SERVER_NAME: {
                "type": "stdio",
                "command": exe,
                "args": ["mcp-read"],
                "env": {
                    SOCKET_ENV: socket,
                    TOKEN_ENV: token,
                }
            }
        }
    })
}

/// Writes the MCP config for a run into `run_dir` with mode 0600 and returns its path.
pub fn write_mcp_config(
    run_dir: &Path,
    exe: &Path,
    socket: &Path,
    token: &str,
) -> std::io::Result<PathBuf> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_config_starts_the_bridge_with_its_token() {
        let config = mcp_config(Path::new("/bin/standin"), Path::new("/s/bridge.sock"), "t1");
        let server = &config["mcpServers"][SERVER_NAME];
        assert_eq!(server["args"][0], "mcp-read");
        assert_eq!(server["env"][TOKEN_ENV], "t1");
        assert_eq!(server["env"][SOCKET_ENV], "/s/bridge.sock");
    }

    #[test]
    fn replies_are_tagged() {
        let reply = BridgeReply::Error {
            message: "no".into(),
        };
        let json = serde_json::to_value(&reply).unwrap();
        assert_eq!(json["status"], "error");
    }
}
