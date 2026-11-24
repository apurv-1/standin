//! GitLab: REST client and the polling intake.
//!
//! Owner: the GitLab engineer (owns every file in `gitlab/`).
//! `client::GitlabClient` implements `traits::GitlabApi`. `intake.rs` turns polls into events.
//!
//! GitLab can only push webhooks to a public URL, which a laptop does not have, so standin polls
//! every `poll.gitlab_minutes` (default 10).

pub mod client;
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
}
