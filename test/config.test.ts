import assert from 'node:assert/strict';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import type { TestContext } from 'node:test';
import { configDir, loadConfig } from '../src/config.ts';
import { log } from '../src/log.ts';

const ENV_FILE = [
  'SLACK_BOT_TOKEN=xoxb-file',
  'SLACK_APP_TOKEN=xapp-file',
  'SLACK_USER_TOKEN=xoxp-file',
  'GITLAB_TOKEN=glpat-file',
].join('\n');

const noGlab = (): string => {
  throw new Error('glab must not be called');
};

interface Setup {
  home: string;
  dir: string;
  env: NodeJS.ProcessEnv;
}

/** A fake home with a config dir inside it. `config` and `envFile` are written when given. */
function setup(t: TestContext, config?: unknown, envFile?: string): Setup {
  const home = mkdtempSync(join(tmpdir(), 'standin-config-'));
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const dir = join(home, '.config', 'standin');
  mkdirSync(dir, { recursive: true });
  if (config !== undefined) {
    writeFileSync(join(dir, 'config.json'), typeof config === 'string' ? config : JSON.stringify(config));
  }
  if (envFile !== undefined) writeFileSync(join(dir, '.env'), envFile, { mode: 0o600 });
  return { home, dir, env: { HOME: home, STANDIN_CONFIG_DIR: dir } };
}

function captureStderr(t: TestContext): string[] {
  const lines: string[] = [];
  t.mock.method(process.stderr, 'write', (chunk: string | Uint8Array) => {
    lines.push(String(chunk));
    return true;
  });
  return lines;
}

function loadError(fn: () => unknown): string {
  try {
    fn();
  } catch (error) {
    return (error as Error).message;
  }
  throw new Error('expected loadConfig to throw');
}

test('configDir uses STANDIN_CONFIG_DIR, else the standin checkout', () => {
  assert.equal(configDir({ HOME: '/home/someone' }), fileURLToPath(new URL('..', import.meta.url)));
  assert.equal(configDir({ HOME: '/home/someone', STANDIN_CONFIG_DIR: '/etc/standin' }), '/etc/standin');
});

test('applies every default when only ownerUserId is set', (t) => {
  const { home, env } = setup(t, { slack: { ownerUserId: 'U012ABC' } }, ENV_FILE);
  assert.deepEqual(loadConfig({ env, glabToken: noGlab }), {
    gitlab: { host: 'gitlab.com', token: 'glpat-file' },
    slack: { botToken: 'xoxb-file', appToken: 'xapp-file', userToken: 'xoxp-file', ownerUserId: 'U012ABC', groupIds: [] },
    policy: { mr_push_fix: 'auto', mr_approve: 'auto', mr_review_comments: 'ask', gitlab_note: 'ask', slack_reply: 'ask', mr_open: 'ask' },
    poll: { gitlabSeconds: 60, slackSeconds: 300 },
    limits: { agentRunsPerDay: 500, fixAttemptsPerMr: 3, runBudgetUsd: 5 },
    models: { triage: 'haiku', work: 'opus' },
    git: { signingKey: null },
    projects: [],
    stateDir: join(fileURLToPath(new URL('..', import.meta.url)), '.state'),
    workDir: null,
  });
});

test('config.json values override defaults, one key at a time', (t) => {
  const { env } = setup(
    t,
    {
      gitlab: { host: 'gitlab.example.com' },
      slack: { ownerUserId: 'U012ABC' },
      policy: { mr_approve: 'ask' },
      poll: { slackSeconds: 600 },
      limits: { runBudgetUsd: 0.5 },
      models: { work: 'sonnet' },
      projects: ['mygroup/'],
      stateDir: '/var/lib/standin',
    },
    ENV_FILE,
  );
  const config = loadConfig({ env, glabToken: noGlab });
  assert.equal(config.gitlab.host, 'gitlab.example.com');
  assert.deepEqual(config.policy, {
    mr_push_fix: 'auto',
    mr_approve: 'ask',
    mr_review_comments: 'ask',
    gitlab_note: 'ask',
    slack_reply: 'ask',
    mr_open: 'ask',
  });
  assert.deepEqual(config.poll, { gitlabSeconds: 60, slackSeconds: 600 });
  assert.equal(config.limits.runBudgetUsd, 0.5);
  assert.deepEqual(config.models, { triage: 'haiku', work: 'sonnet' });
  assert.deepEqual(config.projects, ['mygroup/']);
  assert.equal(config.stateDir, '/var/lib/standin');
});

test('config.example.json is valid and matches the defaults', (t) => {
  const example = readFileSync(join(import.meta.dirname, '..', 'config.example.json'), 'utf8');
  const withExample = setup(t, example, ENV_FILE);
  const minimal = setup(t, { slack: { ownerUserId: 'U0000000000' } }, ENV_FILE);
  const fromExample = loadConfig({ env: withExample.env, glabToken: noGlab });
  const fromDefaults = loadConfig({ env: minimal.env, glabToken: noGlab });

  assert.equal(fromExample.git.signingKey, join(withExample.home, '.ssh', 'id_ed25519.pub'));
  assert.equal(fromExample.workDir, join(withExample.home, 'code'));
  assert.deepEqual(
    { ...fromExample, git: { signingKey: null }, workDir: null },
    fromDefaults,
  );
});

test('parses comments, blank lines, export, quotes, and spacing in .env', (t) => {
  const envFile = [
    '# secrets',
    '',
    'export SLACK_BOT_TOKEN="xoxb-quoted"',
    "SLACK_APP_TOKEN='xapp-single'",
    '  SLACK_USER_TOKEN = xoxp-spaced  ',
    'this line is not an assignment',
    'GITLAB_TOKEN=glpat-with=equals\r',
  ].join('\n');
  const { env } = setup(t, { slack: { ownerUserId: 'U012ABC' } }, envFile);
  const config = loadConfig({ env, glabToken: noGlab });
  assert.equal(config.slack.botToken, 'xoxb-quoted');
  assert.equal(config.slack.appToken, 'xapp-single');
  assert.equal(config.slack.userToken, 'xoxp-spaced');
  assert.equal(config.gitlab.token, 'glpat-with=equals');
});

test('the environment wins over .env, and an empty variable does not hide the file', (t) => {
  const { env } = setup(t, { slack: { ownerUserId: 'U012ABC' } }, ENV_FILE);
  const config = loadConfig({
    env: { ...env, SLACK_BOT_TOKEN: 'xoxb-env', GITLAB_TOKEN: 'glpat-env', SLACK_APP_TOKEN: '' },
    glabToken: noGlab,
  });
  assert.equal(config.slack.botToken, 'xoxb-env');
  assert.equal(config.gitlab.token, 'glpat-env');
  assert.equal(config.slack.appToken, 'xapp-file');
  assert.equal(config.slack.userToken, 'xoxp-file');
});

test('works without a .env file when the environment has every secret', (t) => {
  const { env } = setup(t, { slack: { ownerUserId: 'U012ABC' } });
  const config = loadConfig({
    env: { ...env, SLACK_BOT_TOKEN: 'xoxb-e', SLACK_APP_TOKEN: 'xapp-e', SLACK_USER_TOKEN: 'xoxp-e', GITLAB_TOKEN: 'glpat-e' },
    glabToken: noGlab,
  });
  assert.equal(config.slack.appToken, 'xapp-e');
});

test('falls back to glab for the configured host when GITLAB_TOKEN is absent', (t) => {
  const envFile = ENV_FILE.replace('GITLAB_TOKEN=glpat-file', '');
  const { env } = setup(t, { gitlab: { host: 'gitlab.example.com' }, slack: { ownerUserId: 'U012ABC' } }, envFile);
  const hosts: string[] = [];
  const config = loadConfig({
    env,
    glabToken: (host) => {
      hosts.push(host);
      return 'glpat-from-glab\n';
    },
  });
  assert.deepEqual(hosts, ['gitlab.example.com']);
  assert.equal(config.gitlab.token, 'glpat-from-glab');
});

test('reports a missing GitLab token when glab fails or returns nothing', (t) => {
  const envFile = ENV_FILE.replace('GITLAB_TOKEN=glpat-file', '');
  const { env } = setup(t, { slack: { ownerUserId: 'U012ABC' } }, envFile);
  assert.match(loadError(() => loadConfig({ env, glabToken: noGlab })), /1 problem\(s\):\n  - GITLAB_TOKEN is missing/);
  assert.match(loadError(() => loadConfig({ env, glabToken: () => '  \n' })), /GITLAB_TOKEN is missing/);
});

test('lists every problem in one error and never prints a token value', (t) => {
  const { env } = setup(
    t,
    {
      gitlab: { host: 'https://gitlab.com/' },
      slack: { botToken: 'xoxb-in-the-wrong-file' },
      policy: { mr_approve: 'always', mr_merge: 'auto' },
      poll: { gitlabSeconds: 0, slackSeconds: '300' },
      limits: { agentRunsPerDay: 1.5, runBudgetUsd: -1 },
      models: { work: '' },
      git: { signingKey: 'keys/id.pub' },
      projects: 'mygroup/',
      stateDir: 'state',
      polcy: {},
    },
    'SLACK_BOT_TOKEN=xoxp-secret-wrong-kind\nSLACK_APP_TOKEN=secret-no-prefix\n',
  );
  const message = loadError(() => loadConfig({ env, glabToken: noGlab }));

  const expected = [
    'polcy is not a known setting',
    'slack.botToken is not a known setting',
    'policy.mr_merge is not a known setting',
    'gitlab.host must be a host name',
    'slack.ownerUserId is required',
    'policy.mr_approve must be "auto" or "ask"',
    'poll.gitlabSeconds must be a whole number of at least 1',
    'poll.slackSeconds must be a whole number of at least 1',
    'limits.agentRunsPerDay must be a whole number of at least 0',
    'limits.runBudgetUsd must be a number above 0',
    'models.work must be a non-empty string',
    'git.signingKey must be an absolute path',
    'projects must be an array',
    'stateDir must be an absolute path',
    'SLACK_BOT_TOKEN must be a Slack token that starts with "xoxb-"',
    'SLACK_APP_TOKEN must be a Slack token that starts with "xapp-"',
    'SLACK_USER_TOKEN is missing',
    'GITLAB_TOKEN is missing',
  ];
  for (const problem of expected) assert.ok(message.includes(`  - ${problem}`), `missing problem: ${problem}\n${message}`);
  assert.ok(message.startsWith(`standin configuration has ${expected.length} problem(s):\n`), message);
  assert.doesNotMatch(message, /secret/);
});

test('reads slack.groupIds, drops duplicates, and rejects anything but group ids', (t) => {
  const good = setup(t, { slack: { ownerUserId: 'U012ABC', groupIds: ['S01EXAMPLE1', 'S01EXAMPLE1', 'S03M5MG69U1'] } }, ENV_FILE);
  assert.deepEqual(loadConfig({ env: good.env, glabToken: noGlab }).slack.groupIds, ['S01EXAMPLE1', 'S03M5MG69U1']);

  for (const groupIds of ['S01EXAMPLE1', ['@ui'], ['S1 after:2020-01-01'], [42]]) {
    const bad = setup(t, { slack: { ownerUserId: 'U012ABC', groupIds } }, ENV_FILE);
    assert.match(loadError(() => loadConfig({ env: bad.env, glabToken: noGlab })), /slack\.groupIds must be a list of Slack user group ids/);
  }
});

test('rejects an ownerUserId that is not a Slack member id', (t) => {
  const { env } = setup(t, { slack: { ownerUserId: '@apurv' } }, ENV_FILE);
  assert.match(loadError(() => loadConfig({ env, glabToken: noGlab })), /slack\.ownerUserId must be a Slack member id/);
});

test('reports a missing or malformed config.json together with missing secrets', (t) => {
  const missing = setup(t);
  const missingMessage = loadError(() => loadConfig({ env: missing.env, glabToken: noGlab }));
  assert.ok(missingMessage.includes(`${join(missing.dir, 'config.json')} does not exist`), missingMessage);
  assert.ok(missingMessage.includes('SLACK_BOT_TOKEN is missing'), missingMessage);

  const broken = setup(t, '{ not json', ENV_FILE);
  assert.match(loadError(() => loadConfig({ env: broken.env, glabToken: noGlab })), /config\.json could not be read/);

  const array = setup(t, '[]', ENV_FILE);
  assert.match(loadError(() => loadConfig({ env: array.env, glabToken: noGlab })), /must contain a JSON object/);
});

test('expands a leading ~ in stateDir and git.signingKey', (t) => {
  const { home, env } = setup(
    t,
    { slack: { ownerUserId: 'U012ABC' }, git: { signingKey: '~/.ssh/id_ed25519.pub' }, stateDir: '~/standin-state' },
    ENV_FILE,
  );
  const config = loadConfig({ env, glabToken: noGlab });
  assert.equal(config.git.signingKey, join(home, '.ssh', 'id_ed25519.pub'));
  assert.equal(config.stateDir, join(home, 'standin-state'));
});

test('workDir is null by default, expands a leading ~, and must be absolute', (t) => {
  const owner = { slack: { ownerUserId: 'U012ABC' } };
  const tilde = setup(t, { ...owner, workDir: '~/code' }, ENV_FILE);
  assert.equal(loadConfig({ env: tilde.env, glabToken: noGlab }).workDir, join(tilde.home, 'code'));
  const off = setup(t, { ...owner, workDir: null }, ENV_FILE);
  assert.equal(loadConfig({ env: off.env, glabToken: noGlab }).workDir, null);
  const relative = setup(t, { ...owner, workDir: 'code' }, ENV_FILE);
  assert.match(loadError(() => loadConfig({ env: relative.env, glabToken: noGlab })), /workDir must be an absolute path/);
  const wrongType = setup(t, { ...owner, workDir: 5 }, ENV_FILE);
  assert.match(loadError(() => loadConfig({ env: wrongType.env, glabToken: noGlab })), /workDir must be a path/);
});

test('STANDIN_STATE_DIR is the default stateDir, and config.json overrides it', (t) => {
  const fromEnv = setup(t, { slack: { ownerUserId: 'U012ABC' } }, ENV_FILE);
  assert.equal(loadConfig({ env: { ...fromEnv.env, STANDIN_STATE_DIR: '~/from-env' }, glabToken: noGlab }).stateDir, join(fromEnv.home, 'from-env'));

  const fromFile = setup(t, { slack: { ownerUserId: 'U012ABC' }, stateDir: '/from/file' }, ENV_FILE);
  assert.equal(loadConfig({ env: { ...fromFile.env, STANDIN_STATE_DIR: '/from/env' }, glabToken: noGlab }).stateDir, '/from/file');
});

test('reads config from STANDIN_CONFIG_DIR', (t) => {
  const { home, dir } = setup(t, { slack: { ownerUserId: 'U012ABC' } }, ENV_FILE);
  const config = loadConfig({ env: { HOME: join(home, 'elsewhere'), STANDIN_CONFIG_DIR: dir }, glabToken: noGlab });
  assert.equal(config.slack.ownerUserId, 'U012ABC');
});

test('warns when .env is readable by group or others, and stays quiet at 0600', (t) => {
  const { dir, env } = setup(t, { slack: { ownerUserId: 'U012ABC' } }, ENV_FILE);
  const lines = captureStderr(t);

  loadConfig({ env, glabToken: noGlab });
  assert.deepEqual(lines, []);

  chmodSync(join(dir, '.env'), 0o644);
  loadConfig({ env, glabToken: noGlab });
  assert.equal(lines.length, 1);
  assert.match(lines[0] ?? '', /readable by group or others/);
  assert.doesNotMatch(lines[0] ?? '', /xox|glpat/);
});

test('log writes one line with ISO time, message, and compact JSON', (t) => {
  const lines = captureStderr(t);
  log('poll done', { events: 2, error: new Error('boom') });
  log('two\nlines');
  assert.match(lines[0] ?? '', /^\d{4}-\d{2}-\d{2}T[\d:.]+Z poll done \{"events":2,"error":"boom"\}\n$/);
  assert.match(lines[1] ?? '', /^\S+ two\\nlines\n$/);
});

test('log redacts anything that looks like a token', (t) => {
  const lines = captureStderr(t);
  log('auth failed for xoxb-123-abc', { header: 'Bearer glpat-AbC_123', app: 'xapp-1-A0-9' });
  assert.equal(lines.length, 1);
  assert.doesNotMatch(lines[0] ?? '', /123|AbC|A0-9/);
  assert.match(lines[0] ?? '', /auth failed for \[redacted\] \{"header":"Bearer \[redacted\]","app":"\[redacted\]"\}/);
});

test('rejects a config where Slack polling alone uses up the daily run cap', (t) => {
  const tooFast = setup(t, { slack: { ownerUserId: 'U012ABC' }, poll: { slackSeconds: 60 } }, ENV_FILE);
  assert.match(
    loadError(() => loadConfig({ env: tooFast.env, glabToken: noGlab })),
    /limits\.agentRunsPerDay \(500\) must be above the 1440 Slack polls per day that poll\.slackSeconds \(60\) causes/,
  );
  const raised = setup(
    t,
    { slack: { ownerUserId: 'U012ABC' }, poll: { slackSeconds: 60 }, limits: { agentRunsPerDay: 2000 } },
    ENV_FILE,
  );
  assert.equal(loadConfig({ env: raised.env, glabToken: noGlab }).limits.agentRunsPerDay, 2000);
});
