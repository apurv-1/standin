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

/// True when a project path is inside `gitlab.projects`. An empty prefix list allows every
/// project.
///
/// This is the one allowlist check: the intake, the handlers and the bridge all call it.
/// A prefix matches whole path segments, so "group" and "group/" match "group/repo" and
/// "group/sub/repo" but not "groupie/repo", and "group/sub" does not match "group/subother".
/// GitLab paths are case-insensitive, so the comparison is too, and leading or trailing slashes
/// are ignored. A prefix that is empty after trimming matches nothing.
pub fn project_allowed(path: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return true;
    }
    let path = path.trim_matches('/').to_lowercase();
    prefixes.iter().any(|prefix| {
        let prefix = prefix.trim_matches('/').to_lowercase();
        !prefix.is_empty()
            && path
                .strip_prefix(&prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Removes control characters that GitLab text never needs.
///
/// C0 controls other than newline and tab, DEL, and C1 controls are dropped. A carriage return
/// becomes a newline, and "\r\n" becomes one newline. Form feed and vertical tab are dropped
/// because GitLab's quick action parser treats them as whitespace, and Slack does not show them,
/// so a hidden "/approve\u{c}" could otherwise reach GitLab as a command.
pub fn strip_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Makes text safe to post to GitLab: strips control characters and escapes quick actions.
///
/// Every GitLab write of a note body or an MR description goes through this function.
///
/// GitLab runs a line that starts with a quick action ("/approve", "/merge", "/assign @x") as a
/// command of the author. This puts a backslash before the slash. Markdown renders "\/" as a
/// plain slash, so readers see the same text.
///
/// A line counts as a quick action when, after optional whitespace, it has a slash, then one or
/// more letters, digits, "_" or "-", then whitespace or the end of the line. Whitespace here is
/// every character Ruby's `\s` matches, which is what GitLab's command pattern uses: space, tab,
/// carriage return, form feed and vertical tab. Paths such as "/usr/bin/env" and comments such
/// as "// note" do not match and stay as they are.
/// Running it twice gives the same text as running it once.
pub fn neutralize_quick_actions(body: &str) -> String {
    let body = strip_controls(body);
    let mut out = String::with_capacity(body.len() + 8);
    for (index, line) in body.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let indent_len = line.len() - line.trim_start_matches(is_ruby_space).len();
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

/// The characters Ruby's `\s` matches, other than newline.
fn is_ruby_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\u{b}' | '\u{c}')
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
    after_slash[name_len..]
        .chars()
        .next()
        .is_none_or(is_ruby_space)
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
        let prefixes = vec!["group/sub".to_owned(), "acme".to_owned()];
        assert!(project_allowed("group/sub", &prefixes));
        assert!(project_allowed("Group/Sub/repo", &prefixes));
        assert!(!project_allowed("group/subother/repo", &prefixes));
        assert!(project_allowed("acme/tool", &prefixes));
        assert!(!project_allowed("acme-contractors/tool", &prefixes));
        assert!(!project_allowed("acmeevil/x", &prefixes));
        assert!(!project_allowed("group/repo", &["/".to_owned()]));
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
            "\t\\/remove_source_branch\n\\/copy-metadata !1"
        );
    }

    #[test]
    fn form_feed_and_vertical_tab_cannot_hide_a_command() {
        // GitLab ends a command with Ruby's `\s`, which matches form feed and vertical tab.
        assert_eq!(neutralize_quick_actions("/approve\u{c}"), "\\/approve");
        assert_eq!(neutralize_quick_actions("/merge\u{b}\nok"), "\\/merge\nok");
        assert_eq!(neutralize_quick_actions("\u{c}/merge now"), "\\/merge now");
        assert_eq!(neutralize_quick_actions("hi\r/merge\u{7}"), "hi\n\\/merge");
    }

    #[test]
    fn controls_are_stripped_but_text_is_kept() {
        assert_eq!(
            strip_controls("a\u{0}b\u{1b}[31mc\u{85}d\te\r\nf"),
            "ab[31mcd\te\nf"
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
