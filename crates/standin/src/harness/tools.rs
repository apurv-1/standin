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
//!
//! The match is on whole words, so `listen` is not `list` and `settings` is not `set`. A tool part
//! that cannot be read, such as an empty one, is denied. When in doubt, a tool is denied: a wrongly
//! denied read costs the owner a little convenience, while a wrongly allowed write could speak as
//! the owner.

use crate::traits::HarnessInit;

/// Words that make a connector tool a read.
pub const READ_WORDS: &str = "search|read|get|list|fetch|view|query|lookup|describe|history";
/// Words that make a connector tool a write, even when a read word is also present
/// (for example `get_or_create`).
pub const WRITE_WORDS: &str = "send|post|create|update|delete|remove|edit|write|set|add|put|patch|upload|schedule|merge|approve|publish|invite|archive|move|rename|react|reply|save|apply|execute|run|start|stop|cancel|transition";

/// The prefix of every connector tool name.
const CONNECTOR_PREFIX: &str = "mcp__";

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
    name.starts_with(CONNECTOR_PREFIX)
}

/// The tool part of `mcp__<server>__<tool>`: everything after the server name. `None` when the
/// name has no tool part.
fn tool_part(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(CONNECTOR_PREFIX)?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some(tool)
}

/// Splits a name into lowercase words on `_`, `-`, other punctuation, and case changes.
/// `getJiraIssue` gives `get`, `jira`, `issue`; `HTTPGetter` gives `http`, `getter`.
fn words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut out = Vec::new();
    let mut current = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        if c.is_uppercase() && !current.is_empty() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            // A new word starts at "aB" (lower to upper) and at the last capital of "ABc".
            if prev.is_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_uppercase() && next_is_lower)
            {
                out.push(std::mem::take(&mut current));
            }
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn has_word(words: &[String], list: &str) -> bool {
    words.iter().any(|w| list.split('|').any(|item| item == w))
}

/// Drops "merge" where it is part of the noun "merge request", so `list_merge_requests` reads as
/// a list. The tool still needs a read word of its own, so `accept_merge_request` stays denied.
fn without_merge_request_nouns(words: Vec<String>) -> Vec<String> {
    let noun_at: Vec<bool> = (0..words.len())
        .map(|i| {
            words[i] == "merge"
                && words
                    .get(i + 1)
                    .is_some_and(|next| next == "request" || next == "requests")
        })
        .collect();
    words
        .into_iter()
        .zip(noun_at)
        .filter_map(|(word, noun)| (!noun).then_some(word))
        .collect()
}

/// True when a connector tool's name reads as a read, per the module rules.
pub fn is_read_tool(name: &str) -> bool {
    let Some(tool) = tool_part(name) else {
        return false;
    };
    let words = without_merge_request_nouns(words(tool));
    has_word(&words, READ_WORDS) && !has_word(&words, WRITE_WORDS)
}

/// Splits the init tool list into allowed and denied connector tools. Built-in tools are left out.
/// Order follows the init line, without duplicates.
pub fn build_allowlist(init: &HarnessInit) -> ConnectorAllowlist {
    let mut list = ConnectorAllowlist::default();
    for name in init.tools.iter().filter(|name| is_connector_tool(name)) {
        let side = if is_read_tool(name) {
            &mut list.allowed
        } else {
            &mut list.denied
        };
        if !side.contains(name) {
            side.push(name.clone());
        }
    }
    list
}

/// Reads the init fields from an already parsed stream-json value. `None` unless it is a
/// `{"type":"system","subtype":"init"}` object.
pub fn init_from_value(value: &serde_json::Value) -> Option<HarnessInit> {
    if value.get("type")?.as_str()? != "system" || value.get("subtype")?.as_str()? != "init" {
        return None;
    }
    let tools = value
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mcp_servers = value
        .get("mcp_servers")
        .and_then(|s| s.as_array())
        .map(|servers| {
            servers
                .iter()
                .filter_map(|s| {
                    let name = s.get("name")?.as_str()?;
                    let status = s.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    Some((name.to_owned(), status.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let model = value
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_owned();
    Some(HarnessInit {
        tools,
        mcp_servers,
        model,
    })
}

/// Parses one stream-json line. Returns the init info for a `{"type":"system","subtype":"init"}`
/// line and `None` for any other line.
pub fn parse_init_line(line: &str) -> Option<HarnessInit> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    init_from_value(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_tools_are_recognized() {
        assert!(is_connector_tool("mcp__slack__search"));
        assert!(!is_connector_tool("Bash"));
    }

    #[test]
    fn names_split_into_words() {
        assert_eq!(words("getJiraIssue"), ["get", "jira", "issue"]);
        assert_eq!(words("slack_read-thread"), ["slack", "read", "thread"]);
        assert_eq!(words("HTTPGetter"), ["http", "getter"]);
        assert_eq!(words("list2Items"), ["list2", "items"]);
        assert_eq!(words("__"), Vec::<String>::new());
    }

    #[test]
    fn reads_are_allowed() {
        for name in [
            "mcp__slack__slack_search_public",
            "mcp__slack__slack_read_thread",
            "mcp__atlassian__getJiraIssue",
            "mcp__atlassian__searchJiraIssuesUsingJql",
            "mcp__gitlab__list_merge_requests",
            "mcp__gitlab__get_merge_request",
            "mcp__plugin_gitlab_gitlab__get_pipeline",
            "mcp__1a59c906-04da-521d-bda7-7f71b9f9e01c__query",
            "mcp__docs__describe_table",
            "mcp__x__lookupJiraAccountId",
            "mcp__x__history",
        ] {
            assert!(is_read_tool(name), "{name}");
        }
    }

    #[test]
    fn writes_and_unclear_names_are_denied() {
        for name in [
            "mcp__slack__slack_send_message",
            "mcp__slack__slack_send_message_draft",
            "mcp__atlassian__createJiraIssue",
            "mcp__atlassian__executeRead",
            "mcp__x__get_or_create_page",
            "mcp__gitlab__save_note",
            "mcp__slack__slack_add_reaction",
            "mcp__gitlab__accept_merge_request",
            "mcp__gitlab__merge_list",
            "mcp__x__update_list_record",
            // No read word at all.
            "mcp__caveman__caveman_compress",
            "mcp__x__batch",
            // Whole words only.
            "mcp__x__listen",
            "mcp__x__getter",
            // Malformed names.
            "mcp__slack",
            "mcp____read",
            "mcp__slack__",
            "Read",
        ] {
            assert!(!is_read_tool(name), "{name}");
        }
    }

    #[test]
    fn server_words_do_not_count() {
        // The server name says "read", the tool says nothing: denied.
        assert!(!is_read_tool("mcp__read__compress"));
        // The server name says "post", the tool is a read: allowed.
        assert!(is_read_tool("mcp__post_office__list_letters"));
    }

    #[test]
    fn allowlist_splits_connector_tools_only() {
        let init = HarnessInit {
            tools: vec![
                "Bash".into(),
                "Read".into(),
                "mcp__slack__slack_search_public".into(),
                "mcp__slack__slack_send_message".into(),
                "mcp__slack__slack_search_public".into(),
                "mcp__jira__getJiraIssue".into(),
            ],
            mcp_servers: vec![],
            model: String::new(),
        };
        let list = build_allowlist(&init);
        assert_eq!(
            list.allowed,
            ["mcp__slack__slack_search_public", "mcp__jira__getJiraIssue"]
        );
        assert_eq!(list.denied, ["mcp__slack__slack_send_message"]);
    }

    #[test]
    fn init_line_is_parsed() {
        let line = r#"{"type":"system","subtype":"init","cwd":"/x","session_id":"s1",
            "tools":["Bash","mcp__standin__slack_search"],
            "mcp_servers":[{"name":"standin","status":"connected"},{"name":"bad"}],
            "model":"claude-opus-5-5"}"#
            .replace('\n', " ");
        let init = parse_init_line(&line).unwrap();
        assert_eq!(init.tools, ["Bash", "mcp__standin__slack_search"]);
        assert_eq!(
            init.mcp_servers,
            [
                ("standin".to_owned(), "connected".to_owned()),
                ("bad".to_owned(), String::new())
            ]
        );
        assert_eq!(init.model, "claude-opus-5-5");
    }

    #[test]
    fn other_lines_are_not_init() {
        assert!(parse_init_line("").is_none());
        assert!(parse_init_line("not json").is_none());
        assert!(parse_init_line(r#"{"type":"assistant"}"#).is_none());
        assert!(parse_init_line(r#"{"type":"system","subtype":"compact"}"#).is_none());
        assert!(parse_init_line("[1,2]").is_none());
        // An init line without lists still parses, with empty lists.
        let init = parse_init_line(r#"{"type":"system","subtype":"init"}"#).unwrap();
        assert!(init.tools.is_empty());
    }
}
