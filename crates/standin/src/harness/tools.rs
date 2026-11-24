//! The owner lane connector allowlist, built from the CLI's `system/init` line.
//!
//! Owner: the harness and bridge engineer.
//! Implements no trait. Pure functions; the probe itself is `Harness::probe`.
//!
//! At startup standin asks the CLI for its tool list (the init line comes before any model call).
//! Connector tools are the ones named `mcp__<server>__<tool>`. A connector tool is allowed only when
//! its tool part, split on `_`, `-` and case changes, has a word matching `READ_WORDS` and no word
//! matching `WRITE_WORDS`. Every other connector tool goes to `--disallowedTools`. Outward writes go
//! through proposals instead.

#![allow(unused_variables)] // Stubs: remove once implemented.

use crate::traits::HarnessInit;

/// Words that make a connector tool a read.
pub const READ_WORDS: &str = "search|read|get|list|fetch|view|query|lookup|describe|history";
/// Words that make a connector tool a write, even when a read word is also present
/// (for example `get_or_create`).
pub const WRITE_WORDS: &str = "send|post|create|update|delete|remove|edit|write|set|add|put|patch|upload|schedule|merge|approve|publish|invite|archive|move|rename|react|reply|save|apply|execute|run|start|stop|cancel|transition";

/// The split of connector tools into allowed and denied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectorAllowlist {
    /// Read-only connector tools, for `--allowedTools`.
    pub allowed: Vec<String>,
    /// Every other connector tool, for `--disallowedTools`.
    pub denied: Vec<String>,
}

/// True for a tool named `mcp__<server>__<tool>`.
pub fn is_connector_tool(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// True when a connector tool's name reads as a read, per the module rules.
pub fn is_read_tool(name: &str) -> bool {
    todo!()
}

/// Splits the init tool list into allowed and denied connector tools. Built-in tools are left out.
pub fn build_allowlist(init: &HarnessInit) -> ConnectorAllowlist {
    todo!()
}

/// Parses one stream-json line. Returns the init info for a `{"type":"system","subtype":"init"}`
/// line and `None` for any other line.
pub fn parse_init_line(line: &str) -> Option<HarnessInit> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_tools_are_recognized() {
        assert!(is_connector_tool("mcp__slack__search"));
        assert!(!is_connector_tool("Bash"));
    }
}
