//! Managed bare clones and worktrees under the state directory.
//!
//! Implements `traits::Repos` with `GitRepos`. Handlers use it for owner lane worktrees; the
//! executor uses it to push.
//!
//! Rules, ported from v1 `src/repos.ts`:
//! - One bare clone per project under `state/repos/<project id>.git`, fetched over SSH. Operations
//!   on one bare clone are serialized.
//! - Worktrees under `state/worktrees/<project id>-<random>`, always detached. The project id in
//!   the name maps a worktree back to its bare clone, and only names of that shape are ever
//!   removed, so a path from anywhere else is never touched.
//! - MR heads come from `refs/merge-requests/<iid>/head`, so fork MRs work for reading.
//! - Commits use the owner's git identity, `--signoff`, and `-S` with `git.signing_key` when set.
//!   Nested `.git` entries in a worktree are refused before committing.
//! - Pushes use `--force-with-lease=<branch>:<base sha>` or create a new branch, never plain force,
//!   never the default branch.
//! - git runs with a scrubbed environment, `GIT_TERMINAL_PROMPT=0`, ssh in batch mode, hooks
//!   turned off, and a timeout.
//! - Never touches the owner's own checkouts.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::model::{PreparedChange, ProjectInfo};
use crate::traits::{Commit, LocalFuture, RepoError, Repos, Worktree};

/// A git command is killed after this long.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Error text from git is cut to this many characters.
const STDERR_CHARS: usize = 400;

/// Variables that pass into git. Everything else is dropped, so no token in the daemon's
/// environment reaches git or ssh.
const GIT_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "SSH_AUTH_SOCK",
    "XDG_CONFIG_HOME",
];

/// The production `Repos`.
#[derive(Debug, Clone)]
pub struct GitRepos {
    pub repos_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub signing_key: Option<PathBuf>,
    /// Overrides the committer name and email. `None` uses the owner's git config. Tests set it.
    pub identity: Option<(String, String)>,
    /// The `git` binary.
    pub git: PathBuf,
    /// One lock per bare clone, because git does not like concurrent fetches or worktree changes
    /// in one repository.
    locks: Rc<RefCell<HashMap<PathBuf, Rc<tokio::sync::Mutex<()>>>>>,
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
            identity: None,
            git: PathBuf::from("git"),
            locks: Rc::new(RefCell::new(HashMap::new())),
        }
    }

    fn lock_for(&self, bare: &Path) -> Rc<tokio::sync::Mutex<()>> {
        Rc::clone(
            self.locks
                .borrow_mut()
                .entry(bare.to_path_buf())
                .or_insert_with(|| Rc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn bare_for(&self, project_id: u64) -> PathBuf {
        self.repos_dir.join(format!("{project_id}.git"))
    }

    /// Maps a directory to its bare clone, or `None` when it is not a worktree this module made.
    fn locate(&self, dir: &Path) -> Option<Located> {
        let name = dir.file_name()?.to_str()?;
        if dir.parent()? != self.worktrees_dir {
            return None;
        }
        let project_id = worktree_project_id(name)?;
        let bare = self.bare_for(project_id);
        Some(Located {
            dir: dir.to_path_buf(),
            git_dir: bare.join("worktrees").join(name),
            bare,
        })
    }

    async fn git(&self, args: &[&str], opts: GitOptions<'_>) -> Result<GitOutput, RepoError> {
        let mut command = Command::new(&self.git);
        command
            .env_clear()
            .envs(git_env(std::env::vars_os()))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(opts.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = opts.git_dir {
            command.env("GIT_DIR", dir);
        }
        if let Some(dir) = opts.work_tree {
            command.env("GIT_WORK_TREE", dir);
        }
        // Hooks from the owner's global config must not run on checkouts other people wrote.
        command.args(["-c", "core.hooksPath=/dev/null"]);
        if let Some((name, email)) = &self.identity {
            command.args(["-c", &format!("user.name={name}")]);
            command.args(["-c", &format!("user.email={email}")]);
        }
        for setting in &opts.config {
            command.args(["-c", setting]);
        }
        command.args(args);
        let what = args.first().copied().unwrap_or("").to_owned();
        let run = async {
            let mut child = command.spawn().map_err(|err| RepoError::Git {
                command: what.clone(),
                stderr: format!("could not start git: {err}"),
            })?;
            if let Some(mut stdin) = child.stdin.take() {
                // git may exit before reading stdin; that shows up as its exit status.
                let _ = stdin.write_all(opts.input.unwrap_or("").as_bytes()).await;
            }
            child.wait_with_output().await.map_err(RepoError::Io)
        };
        let output = match tokio::time::timeout(GIT_TIMEOUT, run).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(RepoError::Git {
                    command: what,
                    stderr: format!("timed out after {} seconds", GIT_TIMEOUT.as_secs()),
                });
            }
        };
        let code = output.status.code();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() || (code.is_some() && code == opts.allow_exit) {
            return Ok(GitOutput {
                code: code.unwrap_or(0),
                stdout,
            });
        }
        Err(RepoError::Git {
            command: what,
            stderr: cut_tail(String::from_utf8_lossy(&output.stderr).trim()),
        })
    }

    /// Clones next to the final path and renames, so a killed clone never looks finished.
    async fn ensure_clone(&self, bare: &Path, url: &str) -> Result<(), RepoError> {
        if bare.join("HEAD").is_file() {
            return Ok(());
        }
        let tmp = bare.with_extension(format!("git.tmp-{}", short_random()));
        let tmp_text = tmp.to_string_lossy().into_owned();
        let result = async {
            self.git(
                &["clone", "--bare", "--quiet", "--", url, &tmp_text],
                GitOptions::at(&self.repos_dir),
            )
            .await?;
            if bare.exists() {
                std::fs::remove_dir_all(bare)?;
            }
            std::fs::rename(&tmp, bare)?;
            Ok(())
        }
        .await;
        if tmp.exists() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        result
    }

    async fn rev_parse(&self, cwd: &Path, git_dir: &Path, rev: &str) -> Result<String, RepoError> {
        let out = self
            .git(
                &["rev-parse", "--verify", "--quiet", rev],
                GitOptions::at(cwd).git_dir(git_dir),
            )
            .await?;
        let sha = out.stdout.trim().to_owned();
        if !is_sha(&sha) {
            return Err(RepoError::Git {
                command: "rev-parse".into(),
                stderr: format!("not a commit: {rev}"),
            });
        }
        Ok(sha)
    }

    async fn remote_head(&self, change: &PreparedChange, cwd: &Path) -> Option<String> {
        let reference = format!("refs/heads/{}", change.branch);
        let out = self
            .git(
                &["ls-remote", "--", &change.project.ssh_url, &reference],
                GitOptions::at(cwd),
            )
            .await
            .ok()?;
        out.stdout.split_whitespace().next().map(str::to_owned)
    }
}

/// Where a worktree and its repository live.
struct Located {
    dir: PathBuf,
    bare: PathBuf,
    git_dir: PathBuf,
}

struct GitOptions<'a> {
    cwd: &'a Path,
    git_dir: Option<&'a Path>,
    work_tree: Option<&'a Path>,
    config: Vec<String>,
    input: Option<&'a str>,
    /// A non-zero exit code that is an answer, not a failure.
    allow_exit: Option<i32>,
}

impl<'a> GitOptions<'a> {
    fn at(cwd: &'a Path) -> GitOptions<'a> {
        GitOptions {
            cwd,
            git_dir: None,
            work_tree: None,
            config: Vec::new(),
            input: None,
            allow_exit: None,
        }
    }

    fn git_dir(mut self, dir: &'a Path) -> Self {
        self.git_dir = Some(dir);
        self
    }

    /// Runs inside a worktree with an explicit repository, so git never trusts a `.git` entry
    /// that the agent edited.
    fn in_worktree(found: &'a Located) -> Self {
        GitOptions {
            cwd: &found.dir,
            git_dir: Some(&found.git_dir),
            work_tree: Some(&found.dir),
            config: Vec::new(),
            input: None,
            allow_exit: None,
        }
    }
}

struct GitOutput {
    code: i32,
    stdout: String,
}

fn git_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    vars.filter(|(k, _)| k.to_str().is_some_and(|k| GIT_ENV_ALLOWLIST.contains(&k)))
        .collect()
}

fn cut_tail(text: &str) -> String {
    let count = text.chars().count();
    if count <= STDERR_CHARS {
        return text.to_owned();
    }
    let tail: String = text.chars().skip(count - STDERR_CHARS).collect();
    format!("...{tail}")
}

fn short_random() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

fn is_sha(value: &str) -> bool {
    (7..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The project id in a worktree name `<project id>-<32 hex>`, or `None` for any other name.
fn worktree_project_id(name: &str) -> Option<u64> {
    let (id, rest) = name.split_once('-')?;
    let valid_rest = rest.len() == 32
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let valid_id = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0');
    if valid_rest && valid_id {
        id.parse().ok()
    } else {
        None
    }
}

/// A clone URL git may be given. It is also passed after `--`; this check keeps errors readable.
fn valid_url(url: &str) -> bool {
    !url.is_empty() && !url.starts_with('-') && !url.chars().any(|c| c.is_control())
}

/// The refs `worktree` accepts: a branch name or `refs/merge-requests/<iid>/head`.
fn fetch_source(git_ref: &str) -> Option<String> {
    if let Some(rest) = git_ref.strip_prefix("refs/merge-requests/") {
        let iid = rest.strip_suffix("/head")?;
        let valid = !iid.is_empty() && iid.bytes().all(|b| b.is_ascii_digit());
        return valid.then(|| git_ref.to_owned());
    }
    valid_branch_name(git_ref).then(|| format!("refs/heads/{git_ref}"))
}

/// Co-authored-by and tool attribution lines never go into the owner's commits.
pub fn clean_message(message: &str) -> String {
    message
        .lines()
        .filter(|line| {
            let lower = line.trim().to_lowercase();
            let attribution = lower
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .starts_with("generated with");
            !lower.starts_with("co-authored-by:") && !attribution
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace('\u{2014}', "-")
        .trim()
        .to_owned()
}

/// git runs commands from the config of a repository it finds below the worktree root, so any
/// `.git` entry other than the root's is refused. The name check ignores case because the
/// default macOS file system does, and covers files too, because a `gitdir:` file points git at a
/// repository elsewhere. Symlinks are not followed, so the walk never leaves the worktree.
fn find_nested_git(root: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(".git")
            {
                if dir == root {
                    continue;
                }
                return Ok(Some(path));
            }
            if entry.file_type()?.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(None)
}

/// Checks a branch name with the rules of `git check-ref-format --branch`, without running git.
/// It is a little stricter than git: only ASCII letters, digits, `_`, `.`, `/` and `-` are allowed.
pub fn valid_branch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name.contains("/.")
        && !name.split('/').any(|part| part.ends_with(".lock"))
        && name != "@"
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
}

impl Repos for GitRepos {
    fn worktree<'a>(
        &'a self,
        project: &'a ProjectInfo,
        git_ref: &'a str,
    ) -> LocalFuture<'a, Result<Worktree, RepoError>> {
        Box::pin(async move {
            if project.id == 0 {
                return Err(RepoError::Refused("invalid project id".into()));
            }
            if !valid_url(&project.ssh_url) {
                return Err(RepoError::Refused("invalid clone URL".into()));
            }
            let Some(source) = fetch_source(git_ref) else {
                return Err(RepoError::Refused(format!("invalid ref {git_ref:?}")));
            };
            std::fs::create_dir_all(&self.repos_dir)?;
            std::fs::create_dir_all(&self.worktrees_dir)?;
            let bare = self.bare_for(project.id);
            let lock = self.lock_for(&bare);
            let _held = lock.lock().await;

            self.ensure_clone(&bare, &project.ssh_url).await?;
            let local = format!("refs/standin/checkout/{}", short_random());
            let spec = format!("+{source}:{local}");
            self.git(
                &[
                    "fetch",
                    "--no-tags",
                    "--quiet",
                    "--",
                    &project.ssh_url,
                    &spec,
                ],
                GitOptions::at(&bare).git_dir(&bare),
            )
            .await?;
            let sha = self
                .rev_parse(&bare, &bare, &format!("{local}^{{commit}}"))
                .await;
            // The temporary ref only pins the fetched commit until the worktree holds it.
            let pinned = async {
                let sha = sha?;
                let name = format!("{}-{}", project.id, uuid::Uuid::new_v4().simple());
                let dir = self.worktrees_dir.join(name);
                let dir_text = dir.to_string_lossy().into_owned();
                self.git(
                    &["worktree", "add", "--detach", "--quiet", &dir_text, &sha],
                    GitOptions::at(&bare).git_dir(&bare),
                )
                .await?;
                Ok(Worktree { dir, base_sha: sha })
            }
            .await;
            let _ = self
                .git(
                    &["update-ref", "-d", &local],
                    GitOptions::at(&bare).git_dir(&bare),
                )
                .await;
            pinned
        })
    }

    fn commit_all<'a>(
        &'a self,
        worktree: &'a Path,
        message: &'a str,
    ) -> LocalFuture<'a, Result<Option<Commit>, RepoError>> {
        Box::pin(async move {
            let Some(found) = self.locate(worktree) else {
                return Err(RepoError::Refused("not a standin worktree".into()));
            };
            let text = clean_message(message);
            if text.is_empty() {
                return Err(RepoError::Refused("empty commit message".into()));
            }
            if let Some(nested) = find_nested_git(&found.dir)? {
                let shown = nested.strip_prefix(&found.dir).unwrap_or(&nested);
                return Err(RepoError::Refused(format!(
                    "nested .git entry at {}",
                    shown.display()
                )));
            }
            self.git(&["add", "-A"], GitOptions::in_worktree(&found))
                .await?;
            let mut quiet = GitOptions::in_worktree(&found);
            quiet.allow_exit = Some(1);
            let staged = self.git(&["diff", "--cached", "--quiet"], quiet).await?;
            if staged.code == 0 {
                return Ok(None);
            }

            let input = format!("{text}\n");
            let mut commit = GitOptions::in_worktree(&found);
            commit.input = Some(&input);
            // The config value alone decides: no key also overrides `commit.gpgsign` in the
            // owner's git config.
            let sign = match &self.signing_key {
                Some(key) => {
                    commit.config = vec![
                        "gpg.format=ssh".into(),
                        format!("user.signingkey={}", key.display()),
                    ];
                    "-S"
                }
                None => "--no-gpg-sign",
            };
            self.git(&["commit", "--quiet", sign, "-s", "-F", "-"], commit)
                .await?;
            let sha = self
                .rev_parse(&found.dir, &found.git_dir, "HEAD^{commit}")
                .await?;
            let stat = self
                .git(
                    &["show", "--stat", "--format=", &sha],
                    GitOptions::in_worktree(&found),
                )
                .await?;
            // -z keeps unusual file names exact: no quoting, and a newline cannot split a name.
            let names = self
                .git(
                    &["show", "--name-only", "-z", "--format=", &sha],
                    GitOptions::in_worktree(&found),
                )
                .await?;
            Ok(Some(Commit {
                sha,
                diff_stat: stat.stdout.trim().to_owned(),
                files: names
                    .stdout
                    .split('\0')
                    .map(|n| n.trim_start_matches('\n'))
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned)
                    .collect(),
            }))
        })
    }

    fn push<'a>(&'a self, change: &'a PreparedChange) -> LocalFuture<'a, Result<(), RepoError>> {
        Box::pin(async move {
            let Some(found) = self.locate(&change.worktree) else {
                return Err(RepoError::Refused("not a standin worktree".into()));
            };
            if !is_sha(&change.commit_sha) {
                return Err(RepoError::Refused("invalid commit sha".into()));
            }
            if !valid_url(&change.project.ssh_url) {
                return Err(RepoError::Refused("invalid clone URL".into()));
            }
            if !valid_branch_name(&change.branch) {
                return Err(RepoError::Refused("invalid branch name".into()));
            }
            if change.branch == change.project.default_branch {
                return Err(RepoError::Refused(
                    "the branch is the default branch".into(),
                ));
            }
            if found.bare != self.bare_for(change.project.id) {
                return Err(RepoError::Refused(
                    "the worktree belongs to another project".into(),
                ));
            }
            let reference = format!("refs/heads/{}", change.branch);
            let lease = match &change.base_sha {
                Some(base) => {
                    if !is_sha(base) {
                        return Err(RepoError::Refused("invalid base sha".into()));
                    }
                    let mut check = GitOptions::in_worktree(&found);
                    check.allow_exit = Some(1);
                    let ancestor = self
                        .git(
                            &["merge-base", "--is-ancestor", base, &change.commit_sha],
                            check,
                        )
                        .await?;
                    if ancestor.code != 0 {
                        return Err(RepoError::Refused(
                            "the commit is not built on the expected base".into(),
                        ));
                    }
                    format!("--force-with-lease={reference}:{base}")
                }
                // An empty expected value means "the ref must not exist", so this only creates.
                None => format!("--force-with-lease={reference}:"),
            };
            let spec = format!("{}:{reference}", change.commit_sha);
            let pushed = self
                .git(
                    &[
                        "push",
                        "--quiet",
                        "--no-verify",
                        &lease,
                        "--",
                        &change.project.ssh_url,
                        &spec,
                    ],
                    GitOptions::in_worktree(&found),
                )
                .await;
            match pushed {
                Ok(_) => Ok(()),
                Err(RepoError::Git { stderr, .. })
                    if stderr.contains("stale info") || stderr.contains("rejected") =>
                {
                    let found_head = self
                        .remote_head(change, &found.dir)
                        .await
                        .unwrap_or_else(|| "(unknown)".into());
                    Err(RepoError::RemoteMoved {
                        expected: change.base_sha.clone().unwrap_or_else(|| "(none)".into()),
                        found: found_head,
                    })
                }
                Err(err) => Err(err),
            }
        })
    }

    fn remove<'a>(&'a self, worktree: &'a Path) -> LocalFuture<'a, Result<(), RepoError>> {
        Box::pin(async move {
            let Some(found) = self.locate(worktree) else {
                // Any path this module did not create is left alone.
                return Ok(());
            };
            let lock = self.lock_for(&found.bare);
            let _held = lock.lock().await;
            if found.bare.is_dir() {
                let dir_text = found.dir.to_string_lossy().into_owned();
                let _ = self
                    .git(
                        &["worktree", "remove", "--force", &dir_text],
                        GitOptions::at(&found.bare).git_dir(&found.bare),
                    )
                    .await;
            }
            if found.dir.exists() {
                std::fs::remove_dir_all(&found.dir)?;
            }
            if found.bare.is_dir() {
                // Drops the bookkeeping entry when git could not remove the worktree itself.
                let _ = self
                    .git(
                        &["worktree", "prune"],
                        GitOptions::at(&found.bare).git_dir(&found.bare),
                    )
                    .await;
            }
            Ok(())
        })
    }

    fn sweep<'a>(&'a self, keep: &'a [PathBuf]) -> LocalFuture<'a, Result<(), RepoError>> {
        Box::pin(async move {
            let entries = match std::fs::read_dir(&self.worktrees_dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            for entry in entries {
                let dir = entry?.path();
                if !keep.contains(&dir) {
                    self.remove(&dir).await?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_timeout_is_minutes() {
        assert_eq!(GIT_TIMEOUT.as_secs(), 300);
    }

    #[test]
    fn branch_names_follow_git_rules() {
        for good in ["standin/fix-a.b_c", "main", "feature/x-1"] {
            assert!(valid_branch_name(good), "{good}");
        }
        for bad in [
            "",
            "-x",
            "a..b",
            "a//b",
            "a.lock",
            "a/",
            "a b",
            "a@{1}",
            "/a",
            "a/.b",
            "@",
            "a/b.lock/c",
            "a~1",
            "a^",
            "a:b",
            "a\\b",
            ".a",
        ] {
            assert!(!valid_branch_name(bad), "{bad}");
        }
    }

    #[test]
    fn only_merge_request_heads_and_branches_are_fetched() {
        assert_eq!(
            fetch_source("refs/merge-requests/12/head").as_deref(),
            Some("refs/merge-requests/12/head")
        );
        assert_eq!(fetch_source("main").as_deref(), Some("refs/heads/main"));
        for bad in [
            "refs/merge-requests//head",
            "refs/merge-requests/1x/head",
            "refs/heads/../x",
            "-upload-pack=evil",
        ] {
            assert_eq!(fetch_source(bad), None, "{bad}");
        }
    }

    #[test]
    fn worktree_names_map_back_to_projects() {
        let id = uuid::Uuid::new_v4().simple().to_string();
        assert_eq!(worktree_project_id(&format!("42-{id}")), Some(42));
        assert_eq!(worktree_project_id("42-abc"), None);
        assert_eq!(worktree_project_id(&format!("042-{id}")), None);
        assert_eq!(worktree_project_id(&format!("x-{id}")), None);

        let repos = GitRepos::new("/s/repos".into(), "/s/worktrees".into(), None);
        let found = repos
            .locate(&PathBuf::from(format!("/s/worktrees/7-{id}")))
            .unwrap();
        assert_eq!(found.bare, PathBuf::from("/s/repos/7.git"));
        assert_eq!(
            found.git_dir,
            PathBuf::from(format!("/s/repos/7.git/worktrees/7-{id}"))
        );
        assert!(
            repos
                .locate(&PathBuf::from(format!("/elsewhere/7-{id}")))
                .is_none()
        );
        assert!(repos.locate(&PathBuf::from("/s/worktrees/w1")).is_none());
    }

    #[test]
    fn commit_messages_lose_attribution_lines() {
        let raw = "fix: handle empty input \u{2014} again\n\nBody.\nCo-authored-by: Bot <b@x>\n\u{1F916} Generated with Some Tool\n";
        assert_eq!(
            clean_message(raw),
            "fix: handle empty input - again\n\nBody."
        );
    }

    #[test]
    fn urls_and_shas_are_checked() {
        assert!(valid_url("git@gitlab.example.com:g/r.git"));
        assert!(!valid_url("-oProxyCommand=x") && !valid_url("") && !valid_url("a\nb"));
        assert!(is_sha("c0ffee1") && !is_sha("C0FFEE1") && !is_sha("abc"));
    }

    #[test]
    fn the_environment_is_scrubbed() {
        let vars = vec![
            (OsString::from("HOME"), OsString::from("/h")),
            (OsString::from("SLACK_BOT_TOKEN"), OsString::from("xoxb")),
            (OsString::from("GITLAB_TOKEN"), OsString::from("glpat")),
            (OsString::from("SSH_AUTH_SOCK"), OsString::from("/a")),
        ];
        let kept: Vec<_> = git_env(vars.into_iter())
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            kept,
            vec![OsString::from("HOME"), OsString::from("SSH_AUTH_SOCK")]
        );
    }

    #[test]
    fn nested_git_entries_are_found() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::create_dir_all(root.path().join("src/sub")).unwrap();
        assert_eq!(find_nested_git(root.path()).unwrap(), None);
        std::fs::write(root.path().join("src/sub/.GIT"), "gitdir: /elsewhere").unwrap();
        assert_eq!(
            find_nested_git(root.path()).unwrap(),
            Some(root.path().join("src/sub/.GIT"))
        );
    }

    /// The full flow against a local bare repository that stands in for GitLab. Only the local
    /// `git` binary runs; nothing touches the network.
    mod local_git {
        use super::*;

        fn sh(dir: &Path, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        struct Setup {
            _tmp: tempfile::TempDir,
            origin: PathBuf,
            repos: GitRepos,
            project: ProjectInfo,
        }

        fn setup() -> Setup {
            let tmp = tempfile::tempdir().unwrap();
            let seed = tmp.path().join("seed");
            std::fs::create_dir_all(&seed).unwrap();
            sh(&seed, &["init", "--quiet"]);
            std::fs::write(seed.join("README.md"), "hello\n").unwrap();
            sh(&seed, &["add", "-A"]);
            sh(&seed, &["commit", "--quiet", "-m", "init"]);
            let origin = tmp.path().join("origin.git");
            sh(
                tmp.path(),
                &["clone", "--quiet", "--bare", "seed", "origin.git"],
            );
            let head = sh(&origin, &["rev-parse", "main"]);
            sh(
                &origin,
                &["update-ref", "refs/merge-requests/3/head", &head],
            );
            let mut repos = GitRepos::new(
                tmp.path().join("state/repos"),
                tmp.path().join("state/worktrees"),
                None,
            );
            repos.identity = Some(("Owner".into(), "owner@example.com".into()));
            let project = ProjectInfo {
                id: 9,
                path: "g/r".into(),
                ssh_url: origin.to_string_lossy().into_owned(),
                default_branch: "main".into(),
            };
            Setup {
                _tmp: tmp,
                origin,
                repos,
                project,
            }
        }

        #[tokio::test]
        async fn worktree_commit_push_and_remove() {
            let s = setup();
            let tree = s
                .repos
                .worktree(&s.project, "refs/merge-requests/3/head")
                .await
                .unwrap();
            assert!(tree.dir.join("README.md").is_file());
            assert_eq!(tree.base_sha, sh(&s.origin, &["rev-parse", "main"]));

            // Nothing changed yet.
            assert_eq!(s.repos.commit_all(&tree.dir, "fix: x").await.unwrap(), None);
            std::fs::write(tree.dir.join("fix.txt"), "fixed\n").unwrap();
            let commit = s
                .repos
                .commit_all(&tree.dir, "fix: add the fix\n\nCo-authored-by: X <x@y>")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(commit.files, vec!["fix.txt".to_owned()]);
            assert!(commit.diff_stat.contains("fix.txt"));

            let mut change = PreparedChange {
                project: s.project.clone(),
                worktree: tree.dir.clone(),
                branch: "standin/fix".into(),
                base_branch: "main".into(),
                commit_sha: commit.sha.clone(),
                base_sha: None,
                commit_message: "fix: add the fix".into(),
                diff_stat: commit.diff_stat.clone(),
                files: commit.files.clone(),
            };
            s.repos.push(&change).await.unwrap();
            assert_eq!(sh(&s.origin, &["rev-parse", "standin/fix"]), commit.sha);
            let message = sh(&s.origin, &["log", "-1", "--format=%B", "standin/fix"]);
            assert!(message.contains("Signed-off-by: Owner <owner@example.com>"));
            assert!(!message.to_lowercase().contains("co-authored-by"));

            // Pushing the same commit again changes nothing and is fine.
            s.repos.push(&change).await.unwrap();

            // A second "new branch" push of another commit finds the branch and is refused.
            std::fs::write(tree.dir.join("more.txt"), "more\n").unwrap();
            let second = s
                .repos
                .commit_all(&tree.dir, "fix: more")
                .await
                .unwrap()
                .unwrap();
            change.commit_sha = second.sha.clone();
            let again = s.repos.push(&change).await.unwrap_err();
            assert!(matches!(again, RepoError::RemoteMoved { .. }), "{again:?}");

            // Never the default branch.
            change.branch = "main".into();
            assert!(matches!(
                s.repos.push(&change).await.unwrap_err(),
                RepoError::Refused(_)
            ));

            // A lease on the wrong base is refused before anything is sent.
            change.branch = "standin/fix".into();
            change.base_sha = Some("1111111".into());
            assert!(s.repos.push(&change).await.is_err());

            s.repos.remove(&tree.dir).await.unwrap();
            assert!(!tree.dir.exists());
            // Removing twice, or a path from elsewhere, is fine and touches nothing.
            s.repos.remove(&tree.dir).await.unwrap();
            s.repos.remove(&s.origin).await.unwrap();
            assert!(s.origin.exists());
        }

        #[tokio::test]
        async fn nested_repositories_are_refused_and_sweep_keeps_what_is_listed() {
            let s = setup();
            let a = s.repos.worktree(&s.project, "main").await.unwrap();
            let b = s.repos.worktree(&s.project, "main").await.unwrap();
            std::fs::create_dir_all(a.dir.join("vendor/x/.git")).unwrap();
            std::fs::write(a.dir.join("vendor/x/f"), "x").unwrap();
            let err = s.repos.commit_all(&a.dir, "fix: x").await.unwrap_err();
            assert!(matches!(err, RepoError::Refused(_)), "{err:?}");

            s.repos.sweep(std::slice::from_ref(&b.dir)).await.unwrap();
            assert!(!a.dir.exists());
            assert!(b.dir.exists());
        }

        #[tokio::test]
        async fn bad_refs_and_urls_are_refused_before_git_runs() {
            let s = setup();
            let mut project = s.project.clone();
            assert!(matches!(
                s.repos.worktree(&project, "a..b").await.unwrap_err(),
                RepoError::Refused(_)
            ));
            project.ssh_url = "--upload-pack=x".into();
            assert!(matches!(
                s.repos.worktree(&project, "main").await.unwrap_err(),
                RepoError::Refused(_)
            ));
        }
    }
}
