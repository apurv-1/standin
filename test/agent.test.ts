import assert from 'node:assert/strict';
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { AgentAbortedError, AgentBudgetError, buildArgs, createRunAgent } from '../src/agent.ts';
import type { AgentRequest, Config, EventKind, Store } from '../src/types.ts';

let dir: string;
const savedBin = process.env.STANDIN_CLAUDE_BIN;

before(() => {
  dir = mkdtempSync(join(tmpdir(), 'standin-agent-'));
});

after(() => {
  rmSync(dir, { recursive: true, force: true });
  if (savedBin === undefined) delete process.env.STANDIN_CLAUDE_BIN;
  else process.env.STANDIN_CLAUDE_BIN = savedBin;
});

function makeConfig(): Config {
  return {
    gitlab: { host: 'gitlab.example.com', token: 'x' },
    slack: { botToken: 'x', appToken: 'x', userToken: 'x', ownerUserId: 'U0OWNER', groupIds: [] },
    policy: {
      mr_push_fix: 'ask',
      mr_approve: 'ask',
      mr_review_comments: 'ask',
      gitlab_note: 'ask',
      slack_reply: 'ask',
      mr_open: 'ask',
    },
    poll: { gitlabSeconds: 60, slackSeconds: 120 },
    limits: { agentRunsPerDay: 5, fixAttemptsPerMr: 2, runBudgetUsd: 1.5 },
    models: { work: 'sonnet' },
    git: { signingKey: null },
    projects: [],
    stateDir: join(dir, 'state'),
    workDir: null,
  };
}

function makeRequest(access: AgentRequest['access'], extra: Partial<AgentRequest> = {}): AgentRequest {
  return {
    label: 'test',
    prompt: 'the prompt; $(touch /nope) `id`',
    schema: { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'] },
    cwd: dir,
    model: 'haiku',
    access,
    ...extra,
  };
}

interface FakeStore {
  store: Store;
  runs: { label: string; cost: number }[];
  cursors: Map<string, string>;
  events: { kind: EventKind; key: string; payload: unknown }[];
}

function makeStore(runsLastDay = 0): FakeStore {
  const runs: FakeStore['runs'] = [];
  const cursors = new Map<string, string>();
  const events: FakeStore['events'] = [];
  const store = {
    agentRunsLastDay: () => runsLastDay,
    recordAgentRun: (label: string, cost: number) => {
      runs.push({ label, cost });
    },
    getCursor: (key: string) => cursors.get(key) ?? null,
    setCursor: (key: string, value: string) => {
      cursors.set(key, value);
    },
    insertEvent: (kind: EventKind, key: string, payload: unknown) => {
      if (events.some((event) => event.key === key)) return null;
      events.push({ kind, key, payload });
      return { id: events.length };
    },
  } as unknown as Store;
  return { store, runs, cursors, events };
}

/** Writes an executable stand-in for the claude CLI and points the runner at it. */
function fakeClaude(name: string, body: string): void {
  const path = join(dir, name);
  writeFileSync(path, `#!/usr/bin/env node\n${body}\n`);
  chmodSync(path, 0o755);
  process.env.STANDIN_CLAUDE_BIN = path;
}

function valueOf(args: string[], flag: string): string | undefined {
  const index = args.indexOf(flag);
  return index === -1 ? undefined : args[index + 1];
}

// ---------- buildArgs ----------

test('buildArgs always passes model, schema, budget, and no persistence, and never the prompt', () => {
  const req = makeRequest('none');
  const args = buildArgs(req, makeConfig());
  assert.equal(args[0], '-p');
  assert.equal(valueOf(args, '--model'), 'haiku');
  assert.equal(valueOf(args, '--output-format'), 'json');
  assert.deepEqual(JSON.parse(valueOf(args, '--json-schema') ?? ''), req.schema);
  assert.equal(valueOf(args, '--max-budget-usd'), '1.5');
  assert.ok(args.includes('--no-session-persistence'));
  assert.ok(!args.includes(req.prompt));
});

test('buildArgs "none" disables every tool and every MCP server', () => {
  const args = buildArgs(makeRequest('none'), makeConfig());
  assert.ok(args.includes('--restricted'));
  assert.ok(args.includes('--strict-mcp-config'));
  assert.equal(valueOf(args, '--tools'), '');
  assert.ok(!args.includes('--mcp-config'));
  assert.ok(!args.includes('--permission-mode'));
});

test('buildArgs "read" grants only Read, Grep, Glob', () => {
  const args = buildArgs(makeRequest('read'), makeConfig());
  assert.ok(args.includes('--restricted'));
  assert.ok(args.includes('--strict-mcp-config'));
  assert.equal(valueOf(args, '--tools'), 'Read,Grep,Glob');
  assert.ok(!args.join(' ').includes('Edit'));
  assert.ok(!args.join(' ').includes('Write'));
  assert.ok(!args.join(' ').includes('Bash'));
  assert.ok(!args.includes('--permission-mode'));
});

test('buildArgs "edit" adds Edit and Write with acceptEdits, and still no shell', () => {
  const args = buildArgs(makeRequest('edit'), makeConfig());
  assert.ok(args.includes('--restricted'));
  assert.ok(args.includes('--strict-mcp-config'));
  assert.equal(valueOf(args, '--tools'), 'Read,Grep,Glob,Edit,Write');
  assert.equal(valueOf(args, '--permission-mode'), 'acceptEdits');
  assert.ok(!args.join(' ').includes('Bash'));
});

// ---------- createRunAgent ----------

test('runAgent throws AgentBudgetError without spawning when the daily cap is reached', async () => {
  fakeClaude('never.js', `require('node:fs').writeFileSync(${JSON.stringify(join(dir, 'never-ran'))}, '1');`);
  const fake = makeStore(5);
  const runAgent = createRunAgent(makeConfig(), fake.store);
  await assert.rejects(runAgent(makeRequest('none')), AgentBudgetError);
  assert.equal(fake.runs.length, 0);
  assert.throws(() => readFileSync(join(dir, 'never-ran')));
});

test('runAgent returns structured output, records the cost, and sends the prompt on stdin', async () => {
  const seen = join(dir, 'seen.json');
  fakeClaude(
    'ok.js',
    `let input = '';
process.stdin.on('data', (c) => (input += c));
process.stdin.on('end', () => {
  require('node:fs').writeFileSync(${JSON.stringify(seen)}, JSON.stringify({ args: process.argv.slice(2), input, cwd: process.cwd() }));
  console.log(JSON.stringify({ is_error: false, structured_output: { ok: true }, total_cost_usd: 0.25, result: 'done' }));
});`,
  );
  const fake = makeStore();
  const config = makeConfig();
  const req = makeRequest('read', { label: 'review' });
  const out = await createRunAgent(config, fake.store)<{ ok: boolean }>(req);

  assert.deepEqual(out, { ok: true });
  assert.deepEqual(fake.runs, [{ label: 'review', cost: 0.25 }]);
  const record = JSON.parse(readFileSync(seen, 'utf8')) as { args: string[]; input: string };
  assert.deepEqual(record.args, buildArgs(req, config));
  assert.equal(record.input, req.prompt);
});

test('runAgent throws when the CLI reports is_error, and still records the run', async () => {
  fakeClaude(
    'is-error.js',
    `console.log(JSON.stringify({ is_error: true, result: 'budget exceeded', total_cost_usd: 0.5, terminal_reason: 'max_budget' }));`,
  );
  const fake = makeStore();
  await assert.rejects(createRunAgent(makeConfig(), fake.store)(makeRequest('none')), /reported an error.*budget exceeded/);
  assert.deepEqual(fake.runs, [{ label: 'test', cost: 0.5 }]);
});

test('runAgent throws on a non-zero exit', async () => {
  fakeClaude('exit.js', `console.error('not logged in'); process.exit(3);`);
  const fake = makeStore();
  await assert.rejects(createRunAgent(makeConfig(), fake.store)(makeRequest('none')), /exited with code 3: not logged in/);
  assert.deepEqual(fake.runs, [{ label: 'test', cost: 0 }]);
});

test('runAgent throws on output that is not JSON', async () => {
  fakeClaude('bad-json.js', `console.log('Welcome to claude {');`);
  const fake = makeStore();
  await assert.rejects(createRunAgent(makeConfig(), fake.store)(makeRequest('none')), /not a JSON object/);
  assert.equal(fake.runs.length, 1);
});

test('runAgent throws when structured_output is missing', async () => {
  fakeClaude('no-output.js', `console.log(JSON.stringify({ is_error: false, result: 'plain text', total_cost_usd: 0.1 }));`);
  const fake = makeStore();
  await assert.rejects(createRunAgent(makeConfig(), fake.store)(makeRequest('none')), /no structured output/);
});

test('runAgent kills the child on timeout', async () => {
  const pidFile = join(dir, 'pid');
  fakeClaude(
    'hang.js',
    `require('node:fs').writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
setTimeout(() => {}, 60000);`,
  );
  const fake = makeStore();
  const started = Date.now();
  await assert.rejects(
    createRunAgent(makeConfig(), fake.store)(makeRequest('none', { timeoutMs: 1000 })),
    /timed out/,
  );
  assert.ok(Date.now() - started < 10000);
  assert.deepEqual(fake.runs, [{ label: 'test', cost: 0 }]);

  const pid = Number(readFileSync(pidFile, 'utf8'));
  await new Promise((resolve) => setTimeout(resolve, 300));
  assert.throws(() => process.kill(pid, 0), 'the child must be gone');
});

test('runAgent kills the child when its signal aborts, and refuses to start after that', async () => {
  const pidFile = join(dir, 'abort-pid');
  fakeClaude(
    'hang-abort.js',
    `require('node:fs').writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
setTimeout(() => {}, 60000);`,
  );
  const fake = makeStore();
  const stopping = new AbortController();
  const runAgent = createRunAgent(makeConfig(), fake.store, { signal: stopping.signal });
  const started = Date.now();
  const running = assert.rejects(runAgent(makeRequest('none')), AgentAbortedError);
  // Wait until the child is really up, as it would be at shutdown.
  while (!existsSync(pidFile)) await new Promise((resolve) => setTimeout(resolve, 20));
  stopping.abort();
  await running;
  assert.ok(Date.now() - started < 10000);

  const pid = Number(readFileSync(pidFile, 'utf8'));
  await new Promise((resolve) => setTimeout(resolve, 300));
  assert.throws(() => process.kill(pid, 0), 'the child must be gone');

  rmSync(pidFile);
  await assert.rejects(runAgent(makeRequest('none')), AgentAbortedError);
  assert.ok(!existsSync(pidFile), 'no child may start after the abort');
});

test('runAgent reports a binary that cannot be started, and does not count it', async () => {
  process.env.STANDIN_CLAUDE_BIN = join(dir, 'does-not-exist');
  const fake = makeStore();
  await assert.rejects(createRunAgent(makeConfig(), fake.store)(makeRequest('none')), /could not start/);
  assert.equal(fake.runs.length, 0);
});
