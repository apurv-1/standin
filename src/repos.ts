import { execFile } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdir, readdir, rename, rm, stat } from 'node:fs/promises';
import { basename, dirname, join, relative, resolve } from 'node:path';
import type { Config, MrRef, Repos } from './types.ts';

const NETWORK_TIMEOUT_MS = 5 * 60_000;
const LOCAL_TIMEOUT_MS = 2 * 60_000;
const MAX_OUTPUT = 64 * 1024 * 1024;
const SHA = /^[0-9a-f]{7,64}$/;
const WORKTREE_NAME = /^(\d+)-\d+-[0-9a-f]{8}$/;

interface GitOptions {
  cwd: string;
  /** Explicit repository, so git never trusts a ".git" entry inside an agent-edited worktree. */
  gitDir?: string;
  workTree?: string;
  /** Extra "key=value" settings passed as "-c". */
  config?: string[];
  network?: boolean;
  input?: string;
  /** A non-zero exit code that is an answer, not a failure. */
  allowExit?: number;
  /** Stop reading after this many characters and report truncation instead of failing. */
  truncateAt?: number;
}

interface GitResult {
  code: number;
  stdout: string;
  truncated: boolean;
}

function git(args: string[], opts: GitOptions): Promise<GitResult> {
  const env: NodeJS.ProcessEnv = {
    ...process.env,
    GIT_TERMINAL_PROMPT: '0',
    // ssh asks on /dev/tty, not stdin. BatchMode makes it fail at once with a readable error.
    GIT_SSH_COMMAND: `${process.env.GIT_SSH_COMMAND || 'ssh'} -o BatchMode=yes`,
  };
  delete env.GIT_DIR;
  delete env.GIT_WORK_TREE;
  if (opts.gitDir) env.GIT_DIR = opts.gitDir;
  if (opts.workTree) env.GIT_WORK_TREE = opts.workTree;
  // Hooks from the owner's global config must not run on untrusted checkouts or add trailers.
  const config = ['core.hooksPath=/dev/null', ...(opts.config ?? [])].flatMap((c) => ['-c', c]);

  return new Promise((done, fail) => {
    const child = execFile(
      'git',
      [...config, ...args],
      {
        cwd: opts.cwd,
        env,
        encoding: 'utf8',
        timeout: opts.network ? NETWORK_TIMEOUT_MS : LOCAL_TIMEOUT_MS,
        maxBuffer: opts.truncateAt ?? MAX_OUTPUT,
      },
      (error, stdout, stderr) => {
        if (!error) return done({ code: 0, stdout, truncated: false });
        if (error.code === 'ERR_CHILD_PROCESS_STDIO_MAXBUFFER' && opts.truncateAt !== undefined) {
          return done({ code: 0, stdout, truncated: true });
        }
        if (typeof error.code === 'number' && error.code === opts.allowExit) {
          return done({ code: error.code, stdout, truncated: false });
        }
        const reason = error.killed ? 'timed out' : stderr.trim() || error.message;
        fail(new Error(`git ${args[0]} failed: ${reason}`));
      },
    );
    // git may exit before reading stdin. That shows up as the exit error above, not here.
    child.stdin?.on('error', () => {});
    child.stdin?.end(opts.input ?? '');
  });
}

function assertSha(sha: string, what: string): void {
  if (typeof sha !== 'string' || !SHA.test(sha)) throw new Error(`Invalid ${what} sha`);
}

function assertId(value: number, what: string): void {
  if (!Number.isSafeInteger(value) || value <= 0) throw new Error(`Invalid ${what}`);
}

function assertUrl(url: string): void {
  // The URL is also passed after "--". This check keeps the error readable.
  if (typeof url !== 'string' || url === '' || url.startsWith('-') || /[\0-\x1f\x7f]/.test(url)) {
    throw new Error('Invalid clone URL');
  }
}

/** Co-authored-by and tool attribution lines never go into the owner's commits. */
function cleanMessage(message: string): string {
  return message
    .split('\n')
    .filter((line) => !/^\s*co-authored-by\s*:/i.test(line) && !/^\W*generated with\b/i.test(line))
    .join('\n')
    .trim();
}

/**
 * git runs commands from the config of a repository it finds below the worktree root: "git add" spawns
 * "git status" inside a submodule path. The explicit GIT_DIR only covers the root, so any other ".git"
 * entry in an agent-edited worktree is refused. The name check ignores case because the default macOS
 * filesystem does, and it covers files too because a "gitdir:" file points git at a repository elsewhere.
 */
async function assertNoNestedGit(root: string, dir = root): Promise<void> {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.name.toLowerCase() === '.git') {
      if (dir === root) continue;
      throw new Error(`Refusing to commit: nested ".git" entry at ${relative(root, path)}`);
    }
    // False for a symlink, so the walk never leaves the worktree.
    if (entry.isDirectory()) await assertNoNestedGit(root, path);
  }
}

export function createRepos(config: Config): Repos {
  const reposRoot = resolve(config.stateDir, 'repos');
  const worktreesRoot = resolve(config.stateDir, 'worktrees');
  const chains = new Map<string, Promise<void>>();

  // git locks do not like concurrent fetches or worktree changes in one repository.
  function serial<T>(bare: string, fn: () => Promise<T>): Promise<T> {
    const next = (chains.get(bare) ?? Promise.resolve()).then(fn);
    chains.set(
      bare,
      next.then(
        () => {},
        () => {},
      ),
    );
    return next;
  }

  /** Maps a directory to its bare clone, or null when it is not a worktree this module created. */
  function locate(dir: string): { dir: string; bare: string; gitDir: string } | null {
    if (typeof dir !== 'string' || dir === '') return null;
    const full = resolve(dir);
    if (dirname(full) !== worktreesRoot) return null;
    const match = WORKTREE_NAME.exec(basename(full));
    if (!match) return null;
    const bare = join(reposRoot, `${match[1]}.git`);
    return { dir: full, bare, gitDir: join(bare, 'worktrees', basename(full)) };
  }

  function inWorktree(dir: string): { cwd: string; gitDir: string; workTree: string } {
    const found = locate(dir);
    if (!found) throw new Error('Not a standin worktree');
    return { cwd: found.dir, gitDir: found.gitDir, workTree: found.dir };
  }

  async function assertBranch(name: string): Promise<void> {
    const ok =
      typeof name === 'string' &&
      name !== '' &&
      (await git(['check-ref-format', `refs/heads/${name}`], { cwd: reposRoot }).then(
        () => true,
        () => false,
      ));
    if (!ok) throw new Error('Invalid branch name');
  }

  async function ensureClone(bare: string, url: string): Promise<void> {
    const exists = await stat(join(bare, 'HEAD')).then(
      () => true,
      () => false,
    );
    if (exists) return;
    // Clone next to the final path and rename, so a killed clone never looks like a finished one.
    const tmp = `${bare}.tmp-${randomBytes(4).toString('hex')}`;
    try {
      await git(['clone', '--bare', '--', url, tmp], { cwd: reposRoot, network: true });
      await rm(bare, { recursive: true, force: true });
      await rename(tmp, bare);
    } finally {
      await rm(tmp, { recursive: true, force: true });
    }
  }

  const repos: Repos = {
    async checkoutMr(mr: MrRef) {
      assertId(mr.projectId, 'project id');
      assertId(mr.iid, 'merge request iid');
      assertUrl(mr.sshUrl);
      await mkdir(reposRoot, { recursive: true });
      await mkdir(worktreesRoot, { recursive: true });
      await assertBranch(mr.targetBranch);

      const bare = join(reposRoot, `${mr.projectId}.git`);
      const refs = `refs/standin/mr/${mr.iid}`;
      // mr.sshUrl is the target project. GitLab keeps the head of every MR there, also for fork MRs.
      const head = `+refs/merge-requests/${mr.iid}/head:${refs}/head`;
      const target = `+refs/heads/${mr.targetBranch}:${refs}/target`;

      return serial(bare, async () => {
        await ensureClone(bare, mr.sshUrl);
        await git(['fetch', '--no-tags', '--', mr.sshUrl, head, target], { cwd: bare, gitDir: bare, network: true });
        const sha = (
          await git(['rev-parse', '--verify', `${refs}/head^{commit}`], { cwd: bare, gitDir: bare })
        ).stdout.trim();
        assertSha(sha, 'head');
        const dir = join(worktreesRoot, `${mr.projectId}-${mr.iid}-${randomBytes(4).toString('hex')}`);
        await git(['worktree', 'add', '--detach', dir, sha], { cwd: bare, gitDir: bare });
        return { dir, sha };
      });
    },

    async checkoutDefault(project) {
      assertId(project.id, 'project id');
      assertUrl(project.sshUrl);
      await mkdir(reposRoot, { recursive: true });
      await mkdir(worktreesRoot, { recursive: true });
      await assertBranch(project.defaultBranch);

      const bare = join(reposRoot, `${project.id}.git`);
      const ref = 'refs/standin/default';

      return serial(bare, async () => {
        await ensureClone(bare, project.sshUrl);
        await git(['fetch', '--no-tags', '--', project.sshUrl, `+refs/heads/${project.defaultBranch}:${ref}`], {
          cwd: bare,
          gitDir: bare,
          network: true,
        });
        const sha = (await git(['rev-parse', '--verify', `${ref}^{commit}`], { cwd: bare, gitDir: bare })).stdout.trim();
        assertSha(sha, 'head');
        // The middle part is the MR iid for checkoutMr. No MR exists yet, so it is 0, which is never a real iid.
        const dir = join(worktreesRoot, `${project.id}-0-${randomBytes(4).toString('hex')}`);
        await git(['worktree', 'add', '--detach', dir, sha], { cwd: bare, gitDir: bare });
        return { dir, sha };
      });
    },

    async diffAgainstTarget(dir: string, mr: MrRef, maxBytes: number) {
      const where = inWorktree(dir);
      assertId(mr.iid, 'merge request iid');
      if (!Number.isSafeInteger(maxBytes) || maxBytes <= 0) throw new Error('Invalid maxBytes');
      // --text: a "-diff" or "binary" attribute in the untrusted checkout must not hide a change from the review.
      const result = await git(
        ['diff', '--no-color', '--no-ext-diff', '--no-textconv', '--text', `refs/standin/mr/${mr.iid}/target...HEAD`, '--'],
        { ...where, truncateAt: maxBytes },
      );
      return { diff: result.stdout, truncated: result.truncated };
    },

    async commitAll(dir: string, message: string) {
      const where = inWorktree(dir);
      const text = cleanMessage(message);
      if (text === '') throw new Error('Empty commit message');

      await assertNoNestedGit(where.cwd);
      await git(['add', '-A'], where);
      const staged = await git(['diff', '--cached', '--quiet'], { ...where, allowExit: 1 });
      if (staged.code === 0) return null;

      const key = config.git.signingKey;
      // The config value alone decides: a null key also overrides "commit.gpgsign" in the owner's git config.
      await git(['commit', key ? '-S' : '--no-gpg-sign', '-s', '-F', '-'], {
        ...where,
        config: key ? ['gpg.format=ssh', `user.signingkey=${key}`] : [],
        input: `${text}\n`,
      });
      const sha = (await git(['rev-parse', '--verify', 'HEAD^{commit}'], where)).stdout.trim();
      const diffStat = (await git(['show', '--stat', '--format=', sha], where)).stdout.trim();
      // -z keeps unusual file names exact: no quoting, and a newline in a name cannot split it.
      const names = (await git(['show', '--name-only', '-z', '--format=', sha], where)).stdout;
      return { sha, diffStat, files: names.split('\0').filter((name) => name !== '') };
    },

    async push(dir: string, mr: MrRef, commitSha: string, baseSha: string) {
      if (mr.fromFork) throw new Error('Refusing to push: the source branch lives in a fork');
      const where = inWorktree(dir);
      assertSha(commitSha, 'commit');
      assertSha(baseSha, 'base');
      assertUrl(mr.sshUrl);
      await assertBranch(mr.sourceBranch);

      const ancestor = await git(['merge-base', '--is-ancestor', baseSha, commitSha], { ...where, allowExit: 1 });
      if (ancestor.code !== 0) throw new Error('Refusing to push: the commit is not built on the expected base');

      const branch = `refs/heads/${mr.sourceBranch}`;
      await git(
        ['push', `--force-with-lease=${branch}:${baseSha}`, '--', mr.sshUrl, `${commitSha}:${branch}`],
        { ...where, network: true },
      );
    },

    async pushNewBranch(dir: string, sshUrl: string, commitSha: string, branch: string, defaultBranch: string) {
      const where = inWorktree(dir);
      assertSha(commitSha, 'commit');
      assertUrl(sshUrl);
      await assertBranch(branch);
      if (typeof defaultBranch !== 'string' || defaultBranch === '') throw new Error('Invalid default branch name');
      if (branch === defaultBranch) throw new Error('Refusing to push: the branch is the default branch');

      const ref = `refs/heads/${branch}`;
      // A lease with an empty expected value means "the ref must not exist", so this can only create the branch.
      await git(['push', `--force-with-lease=${ref}:`, '--', sshUrl, `${commitSha}:${ref}`], { ...where, network: true });
    },

    async remove(dir: string) {
      const found = locate(dir);
      if (!found) return;
      await serial(found.bare, async () => {
        const bareGit = (args: string[]) =>
          git(args, { cwd: reposRoot, gitDir: found.bare }).catch(() => {});
        await bareGit(['worktree', 'remove', '--force', found.dir]);
        await rm(found.dir, { recursive: true, force: true });
        // Drops the bookkeeping entry when git could not remove the worktree itself.
        await bareGit(['worktree', 'prune']);
      });
    },

    async sweep(keep: string[]) {
      const kept = new Set(keep.map((dir) => resolve(dir)));
      const names = await readdir(worktreesRoot).catch(() => [] as string[]);
      for (const name of names) {
        const dir = join(worktreesRoot, name);
        // "remove" ignores any name this module did not create.
        if (!kept.has(dir)) await repos.remove(dir);
      }
    },
  };
  return repos;
}
