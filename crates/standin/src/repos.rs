//! Managed bare clones and worktrees under the state directory.
//!
//! Owner: the policy and executor engineer.
//! Implements `traits::Repos` with `GitRepos`. Handlers use it for owner lane worktrees; the
//! executor uses it to push.
//!
//! Rules, ported from v1 `src/repos.ts`:
//! - One bare clone per project under `state/repos/<project id>.git`, fetched over SSH. Operations
//!   on one bare clone are serialized.
//! - Worktrees under `state/worktrees/<uuid>`, always detached.
//! - MR heads come from `refs/merge-requests/<iid>/head`, so fork MRs work for reading.
//! - Commits use the owner's git identity, `--signoff`, and `-S` with `git.signing_key` when set.
//!   Nested `.git` directories in a worktree are refused before committing.
//! - Pushes use `--force-with-lease=<branch>:<base sha>` or create a new branch, never plain force,
//!   never the default branch, never a fork.
//! - git runs with a scrubbed environment, `GIT_TERMINAL_PROMPT=0`, and a timeout.
//! - Never touches the owner's own checkouts.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{PreparedChange, ProjectInfo};
use crate::traits::{Commit, LocalFuture, RepoError, Repos, Worktree};

/// A git command is killed after this long.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The production `Repos`.
#[derive(Debug, Clone)]
pub struct GitRepos {
    pub repos_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub signing_key: Option<PathBuf>,
}

impl GitRepos {
    pub fn new(
        repos_dir: PathBuf,
        worktrees_dir: PathBuf,
        signing_key: Option<PathBuf>,
    ) -> GitRepos {
        GitRepos {
            repos_dir,
            worktrees_dir,
            signing_key,
        }
    }
}

/// Checks a branch name with the rules of `git check-ref-format --branch`, without running git.
pub fn valid_branch_name(name: &str) -> bool {
    todo!()
}

impl Repos for GitRepos {
    fn worktree<'a>(
        &'a self,
        project: &'a ProjectInfo,
        git_ref: &'a str,
    ) -> LocalFuture<'a, Result<Worktree, RepoError>> {
        todo!()
    }

    fn commit_all<'a>(
        &'a self,
        worktree: &'a Path,
        message: &'a str,
    ) -> LocalFuture<'a, Result<Option<Commit>, RepoError>> {
        todo!()
    }

    fn push<'a>(&'a self, change: &'a PreparedChange) -> LocalFuture<'a, Result<(), RepoError>> {
        todo!()
    }

    fn remove<'a>(&'a self, worktree: &'a Path) -> LocalFuture<'a, Result<(), RepoError>> {
        todo!()
    }

    fn sweep<'a>(&'a self, keep: &'a [PathBuf]) -> LocalFuture<'a, Result<(), RepoError>> {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_timeout_is_minutes() {
        assert_eq!(GIT_TIMEOUT.as_secs(), 300);
    }
}
