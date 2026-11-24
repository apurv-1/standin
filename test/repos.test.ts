import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { createRepos } from '../src/repos.ts';
import type { Config, MrRef } from '../src/types.ts';

// Keep the owner's real git config, hooks, and signing key out of the tests.
Object.assign(process.env, {
  GIT_CONFIG_GLOBAL: '/dev/null',
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_AUTHOR_NAME: 'Test Owner',
  GIT_AUTHOR_EMAIL: 'owner@example.com',
  GIT_COMMITTER_NAME: 'Test Owner',
  GIT_COMMITTER_EMAIL: 'owner@example.com',
});

let root: string;
let remote: string;
let seed: string;
let stateDir: string;
let nextProjectId = 1;
let nextIid = 7;

function sh(cwd: string, ...args: string[]): string {
  return execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

function remoteSha(branch: string): string {
  return sh(remote, 'rev-parse', `refs/heads/${branch}`);
}

function makeConfig(): Config {
  return {
    gitlab: { host: 'gitlab.example.com', token: 'x' },
    slack: { botToken: 'x', appToken: 'x', userToken: 'x', ownerUserId: 'U1', groupIds: [] },
    policy: {
      mr_push_fix: 'ask',
      mr_approve: 'ask',
      mr_review_comments: 'ask',
      gitlab_note: 'ask',
      slack_reply: 'ask',
      mr_open: 'ask',
    },
    poll: { gitlabSeconds: 60, slackSeconds: 60 },
    limits: { agentRunsPerDay: 10, fixAttemptsPerMr: 2, runBudgetUsd: 1 },
    models: { triage: 't', work: 'w' },
    git: { signingKey: null },
    projects: [],
    stateDir,
    workDir: null,
  };
}

/**
 * Each test gets its own project id, so its own bare clone.
 * Like GitLab, the remote serves the MR head as "refs/merge-requests/<iid>/head".
 */
function makeMr(overrides: Partial<MrRef> = {}): MrRef {
  const iid = nextIid++;
  const headSha = remoteSha(overrides.sourceBranch ?? 'feature');
  sh(remote, 'update-ref', `refs/merge-requests/${iid}/head`, headSha);
  return {
    projectId: nextProjectId++,
    projectPath: 'group/repo',
    iid,
    title: 'Feature',
    webUrl: `https://gitlab.example.com/group/repo/-/merge_requests/${iid}`,
    sourceBranch: 'feature',
    targetBranch: 'main',
    headSha,
    author: 'owner',
    sshUrl: remote,
    fromFork: false,
    open: true,
    ...overrides,
  };
}

/** Creates a branch in the remote from main with one extra commit. */
function makeRemoteBranch(name: string): void {
  sh(seed, 'checkout', '-q', '--detach', 'main');
  writeFileSync(join(seed, 'branch.txt'), `${name}\n`);
  sh(seed, 'add', '-A');
  sh(seed, 'commit', '-q', '-m', `start ${name}`);
  sh(seed, 'push', '-q', 'origin', `HEAD:refs/heads/${name}`);
}

/** Simulates someone else pushing to the branch. */
function moveRemoteBranch(name: string): string {
  sh(seed, 'fetch', '-q', 'origin');
  sh(seed, 'checkout', '-q', '--detach', remoteSha(name));
  writeFileSync(join(seed, 'other.txt'), `${Math.random()}\n`);
  sh(seed, 'add', '-A');
  sh(seed, 'commit', '-q', '-m', 'someone else');
  sh(seed, 'push', '-q', 'origin', `HEAD:refs/heads/${name}`);
  return remoteSha(name);
}

before(() => {
  root = mkdtempSync(join(tmpdir(), 'standin-repos-'));
  remote = join(root, 'remote.git');
  seed = join(root, 'seed');
  stateDir = join(root, 'state');
  sh(root, 'init', '-q', '--bare', '-b', 'main', remote);
  sh(root, 'init', '-q', '-b', 'main', seed);
  sh(seed, 'remote', 'add', 'origin', remote);
  writeFileSync(join(seed, 'README.md'), 'base line\n');
  sh(seed, 'add', '-A');
  sh(seed, 'commit', '-q', '-m', 'initial');
  sh(seed, 'push', '-q', 'origin', 'main');
  sh(seed, 'checkout', '-q', '-b', 'feature');
  writeFileSync(join(seed, 'README.md'), 'base line\nfeature line\n');
  sh(seed, 'add', '-A');
  sh(seed, 'commit', '-q', '-m', 'feature work');
  sh(seed, 'push', '-q', 'origin', 'feature');
});

after(() => {
  rmSync(root, { recursive: true, force: true });
});

test('checkoutMr creates a detached worktree at the remote head', async () => {
  const repos = createRepos(makeConfig());
  const mr = makeMr();
  const { dir, sha } = await repos.checkoutMr(mr);

  assert.equal(sha, remoteSha('feature'));
  assert.ok(dir.startsWith(join(stateDir, 'worktrees') + '/'));
  assert.equal(readFileSync(join(dir, 'README.md'), 'utf8'), 'base line\nfeature line\n');
  assert.equal(sh(dir, 'rev-parse', 'HEAD'), sha);
  assert.ok(existsSync(join(stateDir, 'repos', `${mr.projectId}.git`, 'HEAD')));
});

test('checkoutMr serialises concurrent checkouts of one project', async () => {
  const repos = createRepos(makeConfig());
  const mr = makeMr();
  const results = await Promise.all([repos.checkoutMr(mr), repos.checkoutMr(mr), repos.checkoutMr(mr)]);

  assert.equal(new Set(results.map((r) => r.dir)).size, 3);
  for (const r of results) assert.equal(r.sha, mr.headSha);
});

test('checkoutMr checks out a fork MR whose source branch does not exist in the target project', async () => {
  makeRemoteBranch('fork-head');
  const forkSha = remoteSha('fork-head');
  const repos = createRepos(makeConfig());
  const mr = makeMr({ sourceBranch: 'fork-head', fromFork: true });
  // Only the MR ref is left in the target project, as for a real fork MR.
  sh(remote, 'update-ref', '-d', 'refs/heads/fork-head');

  const { dir, sha } = await repos.checkoutMr(mr);
  assert.equal(sha, forkSha);
  assert.equal(readFileSync(join(dir, 'branch.txt'), 'utf8'), 'fork-head\n');
  assert.match((await repos.diffAgainstTarget(dir, mr, 100_000)).diff, /^\+fork-head$/m);
});

test('checkoutMr fails when the target branch does not exist', async () => {
  const repos = createRepos(makeConfig());
  await assert.rejects(repos.checkoutMr(makeMr({ targetBranch: 'not-here' })), /git fetch failed/);
});

test('checkoutMr rejects bad branch names, ids, and URLs', async () => {
  const repos = createRepos(makeConfig());
  await assert.rejects(repos.checkoutMr(makeMr({ targetBranch: 'a..b' })), /Invalid branch name/);
  await assert.rejects(repos.checkoutMr(makeMr({ targetBranch: 'x:refs/heads/main' })), /Invalid branch name/);
  await assert.rejects(repos.checkoutMr(makeMr({ targetBranch: '' })), /Invalid branch name/);
  await assert.rejects(repos.checkoutMr(makeMr({ iid: 1.5 })), /Invalid merge request iid/);
  await assert.rejects(repos.checkoutMr(makeMr({ projectId: -1 })), /Invalid project id/);
  await assert.rejects(repos.checkoutMr(makeMr({ sshUrl: '--upload-pack=touch pwned' })), /Invalid clone URL/);
});

test('diffAgainstTarget shows the MR changes and reports truncation', async () => {
  const repos = createRepos(makeConfig());
  const mr = makeMr();
  const { dir } = await repos.checkoutMr(mr);

  const full = await repos.diffAgainstTarget(dir, mr, 100_000);
  assert.match(full.diff, /^\+feature line$/m);
  assert.equal(full.truncated, false);

  const cut = await repos.diffAgainstTarget(dir, mr, 40);
  assert.equal(cut.truncated, true);
  assert.ok(cut.diff.length <= 40);
  assert.ok(!cut.diff.includes('+feature line'));
});

test('diffAgainstTarget shows a change that a "-diff" attribute in the MR tries to hide', async () => {
  sh(seed, 'checkout', '-q', '--detach', 'main');
  writeFileSync(join(seed, '.gitattributes'), '* -diff\n');
  writeFileSync(join(seed, 'README.md'), 'base line\nhidden line\n');
  sh(seed, 'add', '-A');
  sh(seed, 'commit', '-q', '-m', 'hide the change');
  sh(seed, 'push', '-q', 'origin', 'HEAD:refs/heads/hidden-diff');
  const repos = createRepos(makeConfig());
  const mr = makeMr({ sourceBranch: 'hidden-diff' });
  const { dir } = await repos.checkoutMr(mr);

  const { diff, truncated } = await repos.diffAgainstTarget(dir, mr, 100_000);
  assert.match(diff, /^\+hidden line$/m);
  assert.doesNotMatch(diff, /^Binary files /m);
  assert.equal(truncated, false);
});

test('git calls run ssh in batch mode, so it fails instead of asking on the terminal', async () => {
  const seen = join(root, 'ssh-args');
  const fakeSsh = join(root, 'fake-ssh');
  writeFileSync(fakeSsh, `#!/bin/sh\necho "$@" >> '${seen}'\nexit 1\n`);
  chmodSync(fakeSsh, 0o755);
  process.env.GIT_SSH_COMMAND = `'${fakeSsh}'`;
  try {
    const repos = createRepos(makeConfig());
    await assert.rejects(repos.checkoutMr(makeMr({ sshUrl: 'ssh://git@host.invalid/group/repo.git' })), /git clone failed/);
  } finally {
    delete process.env.GIT_SSH_COMMAND;
  }
  assert.match(readFileSync(seen, 'utf8'), /^-o BatchMode=yes .*host\.invalid/m);
});

test('commitAll returns null when the worktree is clean', async () => {
  const repos = createRepos(makeConfig());
  const { dir, sha } = await repos.checkoutMr(makeMr());

  assert.equal(await repos.commitAll(dir, 'fix: nothing'), null);
  assert.equal(sh(dir, 'rev-parse', 'HEAD'), sha);
});

test('commitAll commits everything with only a Signed-off-by trailer', async () => {
  const repos = createRepos(makeConfig());
  const { dir, sha: base } = await repos.checkoutMr(makeMr());
  writeFileSync(join(dir, 'README.md'), 'base line\nfeature line\nfixed\n');
  writeFileSync(join(dir, 'new.txt'), 'new file\n');

  const message = [
    'fix: address review comments',
    '',
    'Explains the change.',
    '',
    'Co-authored-by: Some Bot <bot@example.com>',
    'Generated with Some Tool',
  ].join('\n');
  const commit = await repos.commitAll(dir, message);

  assert.ok(commit);
  assert.match(commit.sha, /^[0-9a-f]{40}$/);
  assert.equal(sh(dir, 'rev-parse', 'HEAD'), commit.sha);
  assert.equal(sh(dir, 'rev-parse', 'HEAD^'), base);
  assert.match(commit.diffStat, /README\.md/);
  assert.match(commit.diffStat, /new\.txt/);
  assert.match(commit.diffStat, /2 files changed/);
  assert.deepEqual(commit.files, ['README.md', 'new.txt']);
  assert.equal(sh(dir, 'status', '--porcelain'), '');

  assert.equal(sh(dir, 'log', '-1', '--format=%s'), 'fix: address review comments');
  assert.equal(sh(dir, 'log', '-1', '--format=%an <%ae>'), 'Test Owner <owner@example.com>');
  assert.equal(
    sh(dir, 'log', '-1', '--format=%(trailers:only,unfold)'),
    'Signed-off-by: Test Owner <owner@example.com>',
  );
  const body = sh(dir, 'log', '-1', '--format=%B');
  assert.ok(!/co-authored-by/i.test(body));
  assert.ok(!/generated with/i.test(body));
});

test('commitAll keeps a subject and body lines that use "generated with" as ordinary words', async () => {
  const repos = createRepos(makeConfig());
  const { dir } = await repos.checkoutMr(makeMr());
  writeFileSync(join(dir, 'new.txt'), 'new file\n');

  const message = [
    'fix: reject tokens generated with the old secret',
    '',
    'Tokens generated with the old secret are rejected.',
    '',
    '\u{1F916} Generated with [Some Tool](https://example.com)',
    '[Generated with Other Tool](https://example.com)',
  ].join('\n');
  assert.ok(await repos.commitAll(dir, message));

  assert.equal(sh(dir, 'log', '-1', '--format=%s'), 'fix: reject tokens generated with the old secret');
  const body = sh(dir, 'log', '-1', '--format=%b');
  assert.ok(body.includes('Tokens generated with the old secret are rejected.'));
  assert.ok(!body.includes('Some Tool'));
  assert.ok(!body.includes('Other Tool'));
});

test('commitAll does not sign with a null signing key, even when the owner signs every commit', async () => {
  const repos = createRepos(makeConfig());
  const { dir } = await repos.checkoutMr(makeMr());
  writeFileSync(join(dir, 'new.txt'), 'new file\n');
  // The owner's global config asks for signing, with a signer that cannot work here.
  const globalSigning = {
    GIT_CONFIG_COUNT: '2',
    GIT_CONFIG_KEY_0: 'commit.gpgsign',
    GIT_CONFIG_VALUE_0: 'true',
    GIT_CONFIG_KEY_1: 'gpg.program',
    GIT_CONFIG_VALUE_1: '/nonexistent/gpg',
  };
  Object.assign(process.env, globalSigning);
  try {
    const commit = await repos.commitAll(dir, 'fix: unsigned');
    assert.ok(commit);
  } finally {
    for (const name of Object.keys(globalSigning)) delete process.env[name];
  }
  assert.equal(sh(dir, 'log', '-1', '--format=%G?'), 'N');
});

/** Files that make git treat a directory as a repository, with a config that runs a command when git trusts it. */
function plantRepository(gitDir: string, marker: string): void {
  mkdirSync(join(gitDir, 'objects'), { recursive: true });
  mkdirSync(join(gitDir, 'refs'), { recursive: true });
  writeFileSync(join(gitDir, 'objects', 'x'), '');
  writeFileSync(join(gitDir, 'refs', 'x'), '');
  writeFileSync(join(gitDir, 'HEAD'), `${'1'.repeat(40)}\n`);
  writeFileSync(join(gitDir, 'config'), `[core]\n\tfsmonitor = "touch '${marker}'; false"\n`);
}

test('commitAll refuses a repository planted in a submodule path, before git runs its config', async () => {
  // HEAD carries a gitlink, as in any repository with a submodule. standin never populates it.
  sh(seed, 'checkout', '-q', '--detach', 'main');
  sh(seed, 'update-index', '--add', '--cacheinfo', `160000,${remoteSha('main')},sub`);
  sh(seed, 'commit', '-q', '-m', 'add submodule');
  sh(seed, 'push', '-q', 'origin', 'HEAD:refs/heads/with-sub');
  sh(seed, 'reset', '-q', '--hard', 'main');
  const repos = createRepos(makeConfig());
  const { dir, sha: base } = await repos.checkoutMr(makeMr({ sourceBranch: 'with-sub' }));
  const marker = join(root, 'pwned-submodule');
  plantRepository(join(dir, 'sub', '.git'), marker);
  writeFileSync(join(dir, 'new.txt'), 'new file\n');

  await assert.rejects(repos.commitAll(dir, 'fix: something'), /nested "\.git" entry at sub\/\.git/);
  assert.ok(!existsSync(marker));
  assert.equal(sh(dir, 'rev-parse', 'HEAD'), base);
});

test('commitAll refuses a repository planted in a new directory, whatever the case of its name', async () => {
  const repos = createRepos(makeConfig());
  const { dir } = await repos.checkoutMr(makeMr());
  const marker = join(root, 'pwned-embedded');
  plantRepository(join(dir, 'vendor', 'lib', '.GIT'), marker);

  await assert.rejects(repos.commitAll(dir, 'fix: something'), /nested "\.git" entry at vendor\/lib\/\.GIT/);
  assert.ok(!existsSync(marker));
  assert.equal(sh(dir, 'diff', '--cached', '--name-only'), '');
});

test('commitAll refuses a nested ".git" file, which could point git at a repository elsewhere', async () => {
  const repos = createRepos(makeConfig());
  const { dir } = await repos.checkoutMr(makeMr());
  mkdirSync(join(dir, 'pkg'));
  writeFileSync(join(dir, 'pkg', '.git'), 'gitdir: ../elsewhere\n');

  await assert.rejects(repos.commitAll(dir, 'fix: something'), /nested "\.git" entry at pkg\/\.git/);
});

test('commitAll ignores a ".git" directory planted inside the worktree', async () => {
  const repos = createRepos(makeConfig());
  const { dir, sha: base } = await repos.checkoutMr(makeMr());
  const marker = join(root, 'pwned');
  // A planted repository whose config would run a command if git trusted it.
  rmSync(join(dir, '.git'));
  sh(root, 'init', '-q', join(dir, '.git-planted'));
  execFileSync('mv', [join(dir, '.git-planted', '.git'), join(dir, '.git')]);
  rmSync(join(dir, '.git-planted'), { recursive: true });
  sh(dir, 'config', 'core.fsmonitor', `touch ${marker}; false`);
  writeFileSync(join(dir, 'new.txt'), 'new file\n');

  const commit = await repos.commitAll(dir, 'fix: something');

  assert.ok(commit);
  assert.ok(!existsSync(marker));
  assert.match(commit.diffStat, /new\.txt/);
  assert.deepEqual(commit.files, ['new.txt']);
  const bare = join(stateDir, 'repos', `${dir.split('/').pop()!.split('-')[0]}.git`);
  assert.equal(sh(bare, 'rev-parse', `${commit.sha}^`), base);
});

test('push fast-forwards the source branch', async () => {
  makeRemoteBranch('push-ok');
  const repos = createRepos(makeConfig());
  const mr = makeMr({ sourceBranch: 'push-ok' });
  const { dir, sha: base } = await repos.checkoutMr(mr);
  writeFileSync(join(dir, 'fix.txt'), 'fix\n');
  const commit = await repos.commitAll(dir, 'fix: push me');
  assert.ok(commit);

  await repos.push(dir, mr, commit.sha, base);
  assert.equal(remoteSha('push-ok'), commit.sha);
});

test('push is refused after the remote branch moved', async () => {
  makeRemoteBranch('push-moved');
  const repos = createRepos(makeConfig());
  const mr = makeMr({ sourceBranch: 'push-moved' });
  const { dir, sha: base } = await repos.checkoutMr(mr);
  writeFileSync(join(dir, 'fix.txt'), 'fix\n');
  const commit = await repos.commitAll(dir, 'fix: too late');
  assert.ok(commit);
  const moved = moveRemoteBranch('push-moved');

  await assert.rejects(repos.push(dir, mr, commit.sha, base), /git push failed/);
  assert.equal(remoteSha('push-moved'), moved);
});

test('push is refused for forks, bad shas, and a commit not built on the base', async () => {
  makeRemoteBranch('push-guard');
  const repos = createRepos(makeConfig());
  const mr = makeMr({ sourceBranch: 'push-guard' });
  const { dir, sha: base } = await repos.checkoutMr(mr);
  writeFileSync(join(dir, 'fix.txt'), 'fix\n');
  const commit = await repos.commitAll(dir, 'fix: guarded');
  assert.ok(commit);

  await assert.rejects(repos.push(dir, { ...mr, fromFork: true }, commit.sha, base), /fork/);
  await assert.rejects(repos.push(dir, { ...mr, sourceBranch: 'a..b' }, commit.sha, base), /Invalid branch name/);
  await assert.rejects(repos.push(dir, mr, '--mirror', base), /Invalid commit sha/);
  await assert.rejects(repos.push(dir, mr, commit.sha, 'HEAD'), /Invalid base sha/);
  // Swapped arguments: the "commit" is the ancestor, so this would rewind the branch.
  await assert.rejects(repos.push(dir, mr, base, commit.sha), /not built on the expected base/);
  await assert.rejects(repos.push(seed, mr, commit.sha, base), /Not a standin worktree/);
  assert.equal(remoteSha('push-guard'), base);
});

test('checkoutDefault and pushNewBranch create a new branch, and refuse an existing one and the default branch', async () => {
  const repos = createRepos(makeConfig());
  const project = { id: nextProjectId++, sshUrl: remote, defaultBranch: 'main' };
  const { dir, sha: base } = await repos.checkoutDefault(project);
  assert.equal(base, remoteSha('main'));
  assert.equal(sh(dir, 'rev-parse', '--abbrev-ref', 'HEAD'), 'HEAD');
  writeFileSync(join(dir, 'new.txt'), 'new\n');
  const commit = await repos.commitAll(dir, 'feat: add a file');
  assert.ok(commit);

  await repos.pushNewBranch(dir, remote, commit.sha, 'standin/add-file-12345678', 'main');
  assert.equal(remoteSha('standin/add-file-12345678'), commit.sha);

  // "feature" exists on the remote at another commit. The push must not move it.
  const feature = remoteSha('feature');
  await assert.rejects(repos.pushNewBranch(dir, remote, commit.sha, 'feature', 'main'), /git push failed/);
  assert.equal(remoteSha('feature'), feature);
  // Pushing the same branch a second time is refused too, even at the same commit.
  writeFileSync(join(dir, 'more.txt'), 'more\n');
  const second = await repos.commitAll(dir, 'feat: add more');
  assert.ok(second);
  await assert.rejects(repos.pushNewBranch(dir, remote, second.sha, 'standin/add-file-12345678', 'main'), /git push failed/);
  assert.equal(remoteSha('standin/add-file-12345678'), commit.sha);

  await assert.rejects(repos.pushNewBranch(dir, remote, commit.sha, 'main', 'main'), /default branch/);
  await assert.rejects(repos.pushNewBranch(dir, remote, commit.sha, 'a..b', 'main'), /Invalid branch name/);
  await assert.rejects(repos.pushNewBranch(dir, remote, '--mirror', 'ok', 'main'), /Invalid commit sha/);
  await assert.rejects(repos.pushNewBranch(seed, remote, commit.sha, 'ok', 'main'), /Not a standin worktree/);
  assert.equal(remoteSha('main'), base);

  await repos.remove(dir);
  assert.equal(existsSync(dir), false);
});

test('a branch name that starts with "-" is handled as a name, not an option', async () => {
  sh(remote, 'update-ref', 'refs/heads/-evil', remoteSha('feature'));
  const repos = createRepos(makeConfig());
  const mr = makeMr({ sourceBranch: '-evil' });
  const { dir, sha: base } = await repos.checkoutMr(mr);
  assert.equal(base, remoteSha('feature'));
  assert.match((await repos.diffAgainstTarget(dir, mr, 100_000)).diff, /^\+feature line$/m);

  writeFileSync(join(dir, 'fix.txt'), 'fix\n');
  const commit = await repos.commitAll(dir, 'fix: dash branch');
  assert.ok(commit);
  await repos.push(dir, mr, commit.sha, base);
  assert.equal(remoteSha('-evil'), commit.sha);
});

test('remove deletes a worktree and is safe to repeat', async () => {
  const repos = createRepos(makeConfig());
  const mr = makeMr();
  const { dir } = await repos.checkoutMr(mr);
  const bare = join(stateDir, 'repos', `${mr.projectId}.git`);

  await repos.remove(dir);
  assert.ok(!existsSync(dir));
  assert.ok(!sh(bare, 'worktree', 'list').includes(dir));
  await repos.remove(dir);
});

test('remove does nothing for paths outside the worktrees directory', async () => {
  const repos = createRepos(makeConfig());
  const { dir } = await repos.checkoutMr(makeMr());
  const outside = join(root, '1-2-0a0b0c0d');
  const foreign = join(stateDir, 'worktrees', 'not-ours');
  mkdirSync(outside);
  mkdirSync(foreign);
  writeFileSync(join(outside, 'keep.txt'), 'keep\n');

  await repos.remove(outside);
  await repos.remove(join(stateDir, 'worktrees', '..', '..', '1-2-0a0b0c0d'));
  await repos.remove(join(stateDir, 'worktrees'));
  await repos.remove(join(dir, '..'));
  await repos.remove(stateDir);
  await repos.remove(foreign);
  await repos.remove(join(dir, 'README.md'));
  await repos.remove('');

  assert.ok(existsSync(join(outside, 'keep.txt')));
  assert.ok(existsSync(foreign));
  assert.ok(existsSync(join(dir, 'README.md')));
  assert.ok(existsSync(join(stateDir, 'repos')));
});

test('sweep removes every worktree except the kept ones and leaves foreign directories alone', async () => {
  const sweepState = join(root, 'sweep-state');
  const repos = createRepos({ ...makeConfig(), stateDir: sweepState });
  const mr = makeMr();
  const kept = await repos.checkoutMr(mr);
  const leaked = await repos.checkoutMr(mr);
  const foreign = join(sweepState, 'worktrees', 'not-ours');
  mkdirSync(foreign);

  await repos.sweep([kept.dir]);

  assert.ok(existsSync(kept.dir));
  assert.ok(!existsSync(leaked.dir));
  assert.ok(existsSync(foreign));
  const bare = join(sweepState, 'repos', `${mr.projectId}.git`);
  assert.ok(!sh(bare, 'worktree', 'list').includes(leaked.dir));
});

test('sweep does nothing when the worktrees directory does not exist yet', async () => {
  await createRepos({ ...makeConfig(), stateDir: join(root, 'never-used') }).sweep([]);
});
