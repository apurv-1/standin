//! GitLab: REST client and the polling intake.
//!
//! Owner: the GitLab engineer (owns every file in `gitlab/`).
//! `client::GitlabClient` implements `traits::GitlabApi`. `intake.rs` turns polls into events.
//! `http.rs` is the HTTP layer under the client, swapped for a fake in tests.
//!
//! GitLab can only push webhooks to a public URL, which a laptop does not have, so standin polls
//! every `poll.gitlab_minutes` (default 10).

pub mod client;
pub mod http;
pub mod intake;

/// True when a project path is inside the configured prefixes. An empty prefix list allows every
/// project. A prefix matches whole path segments: "group/" matches "group/repo" but "gro" does not.
pub fn project_allowed(path: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return true;
    }
    prefixes.iter().any(|prefix| {
        let prefix = prefix.trim_end_matches('/');
        path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Escapes GitLab quick actions so a note or an MR description posts words only.
///
/// GitLab runs a line that starts with a quick action ("/approve", "/merge", "/assign @x") as a
/// command of the author. This puts a backslash before the slash. Markdown renders "\/" as a
/// plain slash, so readers see the same text.
///
/// A line counts as a quick action when, after optional spaces or tabs, it has a slash, then one
/// or more letters, digits, "_" or "-", then a space, a tab, or the end of the line. Paths such
/// as "/usr/bin/env" and comments such as "// note" do not match and stay as they are.
/// Running it twice gives the same text as running it once.
pub fn neutralize_quick_actions(body: &str) -> String {
    let mut out = String::with_capacity(body.len() + 8);
    for (index, line) in body.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
        let (indent, rest) = line.split_at(indent_len);
        if is_quick_action(rest) {
            out.push_str(indent);
            out.push('\\');
            out.push_str(rest);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// True when `rest` starts with "/command" followed by whitespace or the end of the line.
fn is_quick_action(rest: &str) -> bool {
    let Some(after_slash) = rest.strip_prefix('/') else {
        return false;
    };
    let name_len = after_slash
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        .count();
    if name_len == 0 {
        return false;
    }
    // A carriage return also ends the line, so "/merge\r\n" is caught too.
    matches!(
        after_slash.as_bytes().get(name_len),
        None | Some(b' ' | b'\t' | b'\r')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_prefixes_match_whole_segments() {
        let prefixes = vec!["group/".to_owned()];
        assert!(project_allowed("group/repo", &prefixes));
        assert!(project_allowed("group/sub/repo", &prefixes));
        assert!(!project_allowed("groupie/repo", &prefixes));
        assert!(project_allowed("anything", &[]));
    }

    #[test]
    fn quick_actions_are_escaped_like_v1() {
        // The same case as v1 test/executor.test.ts.
        let body = "Looks fine\n/approve\n  /merge\n/Assign @someone";
        assert_eq!(
            neutralize_quick_actions(body),
            "Looks fine\n\\/approve\n  \\/merge\n\\/Assign @someone"
        );
    }

    #[test]
    fn paths_and_comments_are_left_alone() {
        let body = "/usr/bin/env node\n// a comment\n/* block */\n/api/v1/users is slow\n/";
        assert_eq!(neutralize_quick_actions(body), body);
    }

    #[test]
    fn quick_actions_mid_line_are_left_alone() {
        let body = "please run /merge later";
        assert_eq!(neutralize_quick_actions(body), body);
    }

    #[test]
    fn tabs_crlf_and_names_with_dashes_are_caught() {
        assert_eq!(
            neutralize_quick_actions("\t/remove_source_branch\r\n/copy-metadata !1"),
            "\t\\/remove_source_branch\r\n\\/copy-metadata !1"
        );
    }

    #[test]
    fn escaping_is_idempotent() {
        let once = neutralize_quick_actions("/merge\n  /approve now");
        assert_eq!(neutralize_quick_actions(&once), once);
    }

    #[test]
    fn empty_and_unicode_text_is_kept() {
        assert_eq!(neutralize_quick_actions(""), "");
        assert_eq!(neutralize_quick_actions("é /merge"), "é /merge");
        assert_eq!(neutralize_quick_actions("/mérge"), "/mérge");
    }
}
