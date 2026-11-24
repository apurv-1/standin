import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { createGitlab } from '../src/gitlab.ts';
import { pollGitlab } from '../src/sources/gitlab.ts';
import type { Config, Deps, EventKind, FeedbackThread, Gitlab, GitlabTodo, MrRef, Store } from '../src/types.ts';

const TOKEN = 'glpat-secret-token';
const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
});

function makeConfig(projects: string[] = []): Config {
  return {
    gitlab: { host: 'gitlab.example.com', token: TOKEN },
    slack: { botToken: '', appToken: '', userToken: '', ownerUserId: 'U1', groupIds: [] },
    policy: { mr_push_fix: 'ask', mr_approve: 'ask', mr_review_comments: 'ask', gitlab_note: 'ask', slack_reply: 'ask', mr_open: 'ask' },
    poll: { gitlabSeconds: 60, slackSeconds: 60 },
    limits: { agentRunsPerDay: 10, fixAttemptsPerMr: 2, runBudgetUsd: 1 },
    models: { triage: 't', work: 'w' },
    git: { signingKey: null },
    projects,
    stateDir: '/nonexistent',
    workDir: null,
  };
}

interface Call {
  method: string;
  path: string;
  query: URLSearchParams;
  token: string | null;
  body: unknown;
}

interface Reply {
  status?: number;
  json?: unknown;
  text?: string;
  nextPage?: string;
}

type Route = (call: Call) => Reply;

/** Replaces global fetch with a router keyed by "METHOD /path". Unknown routes answer 404. */
function stubFetch(routes: Record<string, Route>): Call[] {
  const calls: Call[] = [];
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(String(input));
    assert.equal(url.origin, 'https://gitlab.example.com');
    assert.ok(url.pathname.startsWith('/api/v4'));
    const call: Call = {
      method: init?.method ?? 'GET',
      path: url.pathname.slice('/api/v4'.length),
      query: url.searchParams,
      token: new Headers(init?.headers).get('PRIVATE-TOKEN'),
      body: typeof init?.body === 'string' ? JSON.parse(init.body) : undefined,
    };
    calls.push(call);
    const route = routes[`${call.method} ${call.path}`];
    const reply: Reply = route ? route(call) : { status: 404, json: { message: '404 Not Found' } };
    const headers = new Headers();
    if (reply.nextPage) headers.set('x-next-page', reply.nextPage);
    return new Response(reply.text ?? JSON.stringify(reply.json ?? null), { status: reply.status ?? 200, headers });
  }) as typeof fetch;
  return calls;
}

function rawMr(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: 900,
    iid: 12,
    project_id: 7,
    title: 'Add retries',
    web_url: 'https://gitlab.example.com/group/sub/repo/-/merge_requests/12',
    source_branch: 'feat/retries',
    target_branch: 'main',
    sha: 'abc123',
    author: { username: 'alice' },
    source_project_id: 7,
    target_project_id: 7,
    state: 'opened',
    references: { short: '!12', relative: '!12', full: 'group/sub/repo!12' },
    ...overrides,
  };
}

const userRoute: Route = () => ({ json: { username: 'owner' } });
const project7: Route = () => ({ json: { ssh_url_to_repo: 'git@gitlab.example.com:group/sub/repo.git' } });

const mrRef: MrRef = {
  projectId: 7,
  projectPath: 'group/sub/repo',
  iid: 12,
  title: 'Add retries',
  webUrl: 'https://gitlab.example.com/group/sub/repo/-/merge_requests/12',
  sourceBranch: 'feat/retries',
  targetBranch: 'main',
  headSha: 'abc123',
  author: 'alice',
  sshUrl: 'git@gitlab.example.com:group/sub/repo.git',
  fromFork: false,
  open: true,
};

test('getMr maps the REST shape to MrRef and sends the token header', async () => {
  const calls = stubFetch({
    'GET /projects/7/merge_requests/12': () => ({ json: rawMr() }),
    'GET /projects/7': project7,
  });
  const mr = await createGitlab(makeConfig()).getMr(7, 12);
  assert.deepEqual(mr, mrRef);
  assert.ok(calls.every((call) => call.token === TOKEN));
});

test('fork MRs point at the target project, and its clone URL is cached', async () => {
  const calls = stubFetch({
    'GET /merge_requests': () => ({
      json: [
        rawMr({ iid: 1, source_project_id: 99, references: { full: 'group/sub/repo!1' } }),
        rawMr({ iid: 2, source_project_id: 99, references: { full: 'group/sub/repo!2' } }),
        rawMr({ iid: 3, sha: null, references: { full: 'group/sub/repo!3' } }),
      ],
    }),
    'GET /projects/7': project7,
  });
  const mrs = await createGitlab(makeConfig()).listMyMrs();
  assert.deepEqual(
    mrs.map((mr) => [mr.iid, mr.fromFork, mr.sshUrl]),
    [
      [1, true, 'git@gitlab.example.com:group/sub/repo.git'],
      [2, true, 'git@gitlab.example.com:group/sub/repo.git'],
    ],
  );
  assert.deepEqual(mrs.map((mr) => [mr.projectId, mr.projectPath]), [[7, 'group/sub/repo'], [7, 'group/sub/repo']]);
  // The fork project is never asked: the owner may not be able to read it.
  assert.equal(calls.filter((call) => call.path === '/projects/99').length, 0);
  assert.equal(calls.filter((call) => call.path === '/projects/7').length, 1);
  const list = calls.find((call) => call.path === '/merge_requests');
  assert.equal(list?.query.get('scope'), 'created_by_me');
  assert.equal(list?.query.get('state'), 'opened');
});

test('an MR whose fork was deleted still counts as a fork MR', async () => {
  stubFetch({
    'GET /projects/7/merge_requests/12': () => ({ json: rawMr({ source_project_id: null }) }),
    'GET /projects/7': project7,
  });
  const mr = await createGitlab(makeConfig()).getMr(7, 12);
  assert.equal(mr.fromFork, true);
  assert.equal(mr.sshUrl, 'git@gitlab.example.com:group/sub/repo.git');
});

test('lists follow x-next-page', async () => {
  const calls = stubFetch({
    'GET /merge_requests': (call) =>
      call.query.get('page') === '1'
        ? { json: [rawMr({ iid: 1, references: { full: 'group/sub/repo!1' } })], nextPage: '2' }
        : { json: [rawMr({ iid: 2, references: { full: 'group/sub/repo!2' } })] },
    'GET /projects/7': project7,
  });
  const mrs = await createGitlab(makeConfig()).listMyMrs();
  assert.deepEqual(mrs.map((mr) => mr.iid), [1, 2]);
  const pages = calls.filter((call) => call.path === '/merge_requests').map((call) => call.query.get('page'));
  assert.deepEqual(pages, ['1', '2']);
});

test('pagination stops at the page cap', async () => {
  const calls = stubFetch({
    'GET /todos': (call) => ({ json: [], nextPage: String(Number(call.query.get('page')) + 1) }),
  });
  await createGitlab(makeConfig()).listMentionTodos();
  assert.equal(calls.length, 20);
});

test('listReviewMrs drops MRs the owner already approved', async () => {
  const calls = stubFetch({
    'GET /user': userRoute,
    'GET /merge_requests': () => ({
      json: [
        rawMr({ iid: 1, references: { full: 'group/sub/repo!1' } }),
        rawMr({ iid: 2, references: { full: 'group/sub/repo!2' } }),
      ],
    }),
    'GET /projects/7': project7,
    'GET /projects/7/merge_requests/1/approvals': () => ({
      json: { approved_by: [{ user: { username: 'bob' } }, { user: { username: 'owner' } }] },
    }),
    'GET /projects/7/merge_requests/2/approvals': () => ({ json: { approved_by: [{ user: { username: 'bob' } }] } }),
  });
  const mrs = await createGitlab(makeConfig()).listReviewMrs();
  assert.deepEqual(mrs.map((mr) => mr.iid), [2]);
  const list = calls.find((call) => call.path === '/merge_requests');
  assert.equal(list?.query.get('reviewer_username'), 'owner');
  assert.equal(list?.query.get('wip'), 'no');
  assert.equal(list?.query.get('scope'), 'all');
  assert.equal(calls.filter((call) => call.path === '/user').length, 1);
});

test('listUnresolvedThreads keeps unresolved resolvable discussions and drops system notes', async () => {
  const note = (id: number, extra: Record<string, unknown> = {}) => ({
    id,
    author: { username: 'bob' },
    body: `note ${id}`,
    system: false,
    resolvable: true,
    resolved: false,
    ...extra,
  });
  stubFetch({
    'GET /projects/7/merge_requests/12/discussions': () => ({
      json: [
        { id: 'open', notes: [note(1, { position: { new_path: 'src/a.ts', new_line: 42 } }), note(2, { system: true, resolvable: false })] },
        { id: 'resolved', notes: [note(3, { resolved: true })] },
        { id: 'comment', notes: [note(4, { resolvable: false })] },
        { id: 'removed-line', notes: [note(5, { position: { new_path: 'src/b.ts', new_line: null } })] },
      ],
    }),
  });
  const threads = await createGitlab(makeConfig()).listUnresolvedThreads(mrRef);
  assert.deepEqual(threads, [
    { discussionId: 'open', notes: [{ id: 1, author: 'bob', body: 'note 1', file: 'src/a.ts', line: 42 }] },
    { discussionId: 'removed-line', notes: [{ id: 5, author: 'bob', body: 'note 5', file: 'src/b.ts', line: null }] },
  ]);
});

test('failedPipeline is one cheap call, and failedJobs returns the jobs with truncated log tails', async () => {
  const longLog = Array.from({ length: 400 }, (_, i) => `line ${i}`).join('\n');
  const calls = stubFetch({
    'GET /projects/7/merge_requests/12': () => ({
      json: rawMr({ head_pipeline: { id: 55, sha: 'abc123', status: 'failed', web_url: 'https://gitlab.example.com/p/55' } }),
    }),
    'GET /projects/7/pipelines/55/jobs': () => ({
      json: Array.from({ length: 7 }, (_, i) => ({ id: 100 + i, name: `job${i}`, stage: 'test', web_url: `https://gitlab.example.com/j/${100 + i}` })),
    }),
    'GET /projects/7/jobs/100/trace': () => ({ text: longLog }),
    'GET /projects/7/jobs/101/trace': () => ({ text: 'x'.repeat(20_000) }),
    'GET /projects/7/jobs/102/trace': () => ({ text: 'short' }),
    'GET /projects/7/jobs/103/trace': () => ({ text: '' }),
    'GET /projects/7/jobs/104/trace': () => ({ text: '' }),
  });
  const gitlab = createGitlab(makeConfig());
  assert.deepEqual(await gitlab.failedPipeline(mrRef), { id: 55, webUrl: 'https://gitlab.example.com/p/55' });
  assert.deepEqual(calls.map((call) => call.path), ['/projects/7/merge_requests/12']);

  const jobs = await gitlab.failedJobs(mrRef, 55);
  assert.deepEqual(jobs.map((job) => job.id), [100, 101, 102, 103, 104]);
  const first = jobs[0];
  assert.ok(first);
  assert.equal(first.name, 'job0');
  assert.equal(first.logTail.split('\n').length, 150);
  assert.ok(first.logTail.startsWith('line 250\n'));
  assert.ok(first.logTail.endsWith('line 399'));
  assert.equal(jobs[1]?.logTail.length, 12_000);
  assert.equal(jobs[2]?.logTail, 'short');
  assert.equal(calls.find((call) => call.path.endsWith('/jobs') && call.path.includes('pipelines'))?.query.get('scope[]'), 'failed');
});

test('failedPipeline is null when the MR moved on, for a passing pipeline, or with no pipeline', async () => {
  for (const detail of [
    { sha: 'newer', head_pipeline: { id: 55, sha: 'newer', status: 'failed', web_url: 'u' } },
    { head_pipeline: { id: 55, sha: 'abc123', status: 'success', web_url: 'u' } },
    { head_pipeline: null },
  ]) {
    const calls = stubFetch({ 'GET /projects/7/merge_requests/12': () => ({ json: rawMr(detail) }) });
    assert.equal(await createGitlab(makeConfig()).failedPipeline(mrRef), null);
    assert.equal(calls.length, 1);
  }
});

test('failedPipeline reports a merged results pipeline, whose sha is a temporary merge commit', async () => {
  stubFetch({
    'GET /projects/7/merge_requests/12': () => ({
      json: rawMr({ head_pipeline: { id: 55, sha: 'mergecommit', status: 'failed', web_url: 'https://gitlab.example.com/p/55' } }),
    }),
  });
  assert.deepEqual(await createGitlab(makeConfig()).failedPipeline(mrRef), { id: 55, webUrl: 'https://gitlab.example.com/p/55' });
});

test('failedJobs reports a job without a readable log and still fails on a transient trace error', async () => {
  const job = (id: number) => ({ id, name: `job${id}`, stage: 'test', web_url: `https://gitlab.example.com/j/${id}` });
  const routes: Record<string, Route> = {
    'GET /projects/7/pipelines/55/jobs': () => ({ json: [job(100), job(101), job(102)] }),
    'GET /projects/7/jobs/100/trace': () => ({ status: 404, json: { message: '404 Not Found' } }),
    'GET /projects/7/jobs/101/trace': () => ({ status: 403, json: { message: '403 Forbidden' } }),
    'GET /projects/7/jobs/102/trace': () => ({ text: 'boom' }),
  };
  stubFetch(routes);
  const jobs = await createGitlab(makeConfig()).failedJobs(mrRef, 55);
  assert.deepEqual(
    jobs.map((j) => [j.id, j.logTail]),
    [
      [100, '(no log available)'],
      [101, '(no log available)'],
      [102, 'boom'],
    ],
  );

  stubFetch({ ...routes, 'GET /projects/7/jobs/100/trace': () => ({ status: 500, text: 'down' }) });
  await assert.rejects(createGitlab(makeConfig()).failedJobs(mrRef, 55), /failed with 500/);
});

test('failedJobs drops allowed-to-fail jobs before the cap', async () => {
  const job = (id: number, allowFailure: boolean) => ({
    id,
    name: `job${id}`,
    stage: 'test',
    web_url: `https://gitlab.example.com/j/${id}`,
    allow_failure: allowFailure,
  });
  const calls = stubFetch({
    // GitLab lists the newest job first, so six tolerated failures would fill the cap.
    'GET /projects/7/pipelines/55/jobs': () => ({
      json: [...[206, 205, 204, 203, 202, 201].map((id) => job(id, true)), job(100, false)],
    }),
    'GET /projects/7/jobs/100/trace': () => ({ text: 'the real failure' }),
  });
  const jobs = await createGitlab(makeConfig()).failedJobs(mrRef, 55);
  assert.deepEqual(jobs.map((j) => [j.id, j.logTail]), [[100, 'the real failure']]);
  assert.deepEqual(calls.filter((call) => call.path.endsWith('/trace')).map((call) => call.path), ['/projects/7/jobs/100/trace']);
});

test('listMyMrs skips an MR whose project cannot be read and reports it', async () => {
  const calls = stubFetch({
    'GET /merge_requests': () => ({
      json: [
        rawMr({ iid: 1, project_id: 8, source_project_id: 8, references: { full: 'locked/repo!1' } }),
        rawMr({ iid: 2, references: { full: 'group/sub/repo!2' } }),
      ],
    }),
    'GET /projects/7': project7,
  });
  const logs: string[] = [];
  const mrs = await createGitlab(makeConfig(), (message, extra) => logs.push(`${message} ${String(extra?.error)}`)).listMyMrs();
  assert.deepEqual(mrs.map((mr) => [mr.projectId, mr.iid]), [[7, 2]]);
  assert.equal(logs.length, 1);
  assert.match(logs[0] ?? '', /\/projects\/8 failed with 404/);
  assert.equal(calls.filter((call) => call.path === '/projects/8').length, 1);
});

test('listReviewMrs skips an MR whose approvals call fails and keeps the others', async () => {
  stubFetch({
    'GET /user': userRoute,
    'GET /merge_requests': () => ({
      json: [
        rawMr({ iid: 1, references: { full: 'group/sub/repo!1' } }),
        rawMr({ iid: 2, references: { full: 'group/sub/repo!2' } }),
      ],
    }),
    'GET /projects/7': project7,
    'GET /projects/7/merge_requests/1/approvals': () => ({ status: 500, text: 'down' }),
    'GET /projects/7/merge_requests/2/approvals': () => ({ json: { approved_by: [] } }),
  });
  const logs: string[] = [];
  const mrs = await createGitlab(makeConfig(), (message) => logs.push(message)).listReviewMrs();
  assert.deepEqual(mrs.map((mr) => mr.iid), [2]);
  assert.deepEqual(logs, ['gitlab: skipping group/sub/repo!1']);
});

test('listMentionTodos keeps mentions on MRs and issues only', async () => {
  const todo = (id: number, action: string, targetType: string) => ({
    id,
    action_name: action,
    target_type: targetType,
    target_url: `https://gitlab.example.com/t/${id}`,
    body: `hey @owner ${id}`,
    author: { username: 'bob' },
    project: { id: 7, path_with_namespace: 'group/sub/repo' },
    target: { iid: 30 + id, title: `Target ${id}` },
  });
  const calls = stubFetch({
    'GET /todos': () => ({
      json: [
        todo(1, 'mentioned', 'MergeRequest'),
        todo(2, 'directly_addressed', 'Issue'),
        todo(3, 'assigned', 'MergeRequest'),
        todo(4, 'mentioned', 'Epic'),
      ],
    }),
  });
  const todos = await createGitlab(makeConfig()).listMentionTodos();
  assert.deepEqual(todos.map((t) => t.id), [1, 2]);
  assert.deepEqual(todos[1], {
    id: 2,
    action: 'directly_addressed',
    targetType: 'Issue',
    projectId: 7,
    projectPath: 'group/sub/repo',
    iid: 32,
    targetTitle: 'Target 2',
    targetUrl: 'https://gitlab.example.com/t/2',
    author: 'bob',
    body: 'hey @owner 2',
  });
  assert.equal(calls[0]?.query.get('state'), 'pending');
});

test('write calls hit the right endpoints with the right bodies', async () => {
  const ok: Route = () => ({ status: 201, json: {} });
  const calls = stubFetch({
    'POST /todos/5/mark_as_done': ok,
    'POST /projects/7/merge_requests/12/approve': ok,
    'POST /projects/7/issues/3/notes': ok,
    'POST /projects/7/merge_requests/12/discussions/d1/notes': ok,
  });
  const gitlab = createGitlab(makeConfig());
  await gitlab.markTodoDone(5);
  await gitlab.approve(mrRef, 'abc123');
  await gitlab.createNote({ projectId: 7, kind: 'issues', iid: 3 }, 'hello');
  await gitlab.replyToThread({ projectId: 7, kind: 'merge_requests', iid: 12 }, 'd1', 'done');
  assert.deepEqual(
    calls.map((call) => call.body),
    [undefined, { sha: 'abc123' }, { body: 'hello' }, { body: 'done' }],
  );
});

test('getProject, branchExists, and createMr hit the right endpoints', async () => {
  const calls = stubFetch({
    'GET /projects/group%2Fsub%2Frepo': () => ({
      json: { id: 7, path_with_namespace: 'group/sub/repo', ssh_url_to_repo: 'git@gitlab.example.com:group/sub/repo.git', default_branch: 'main' },
    }),
    'GET /projects/7/repository/branches/feature%2Fx': () => ({ json: { name: 'feature/x' } }),
    'GET /projects/7/repository/branches/broken': () => ({ status: 500, json: {} }),
    'POST /projects/7/merge_requests': () => ({ status: 201, json: { web_url: 'https://gitlab.example.com/group/sub/repo/-/merge_requests/13' } }),
  });
  const gitlab = createGitlab(makeConfig());
  assert.deepEqual(await gitlab.getProject('group/sub/repo'), {
    id: 7,
    path: 'group/sub/repo',
    sshUrl: 'git@gitlab.example.com:group/sub/repo.git',
    defaultBranch: 'main',
  });
  assert.equal(await gitlab.branchExists(7, 'feature/x'), true);
  // Only a 404 means "no such branch". Any other failure must not read as an answer.
  assert.equal(await gitlab.branchExists(7, 'gone'), false);
  await assert.rejects(gitlab.branchExists(7, 'broken'), /failed with 500/);
  const mr = { sourceBranch: 'feature/x', targetBranch: 'main', title: 'feat: add x', description: 'Adds x.' };
  assert.equal(await gitlab.createMr(7, mr), 'https://gitlab.example.com/group/sub/repo/-/merge_requests/13');
  assert.deepEqual(calls.at(-1)?.body, {
    source_branch: 'feature/x',
    target_branch: 'main',
    title: 'feat: add x',
    description: 'Adds x.',
    remove_source_branch: true,
  });
});

test('errors name method, path, and status, and never the token', async () => {
  stubFetch({
    'POST /projects/7/merge_requests/12/approve': () => ({
      status: 409,
      text: `{"message":"SHA does not match HEAD, token ${TOKEN} ${'z'.repeat(500)}"}`,
    }),
  });
  await assert.rejects(createGitlab(makeConfig()).approve(mrRef, 'abc123'), (error: Error) => {
    assert.match(error.message, /POST/);
    assert.match(error.message, /\/projects\/7\/merge_requests\/12\/approve/);
    assert.match(error.message, /409/);
    assert.match(error.message, /SHA does not match HEAD/);
    assert.ok(!error.message.includes(TOKEN));
    assert.ok(error.message.length < 400);
    return true;
  });
});

test('a malformed response is rejected instead of mapped', async () => {
  stubFetch({
    'GET /projects/7/merge_requests/12': () => ({ json: rawMr({ source_branch: 42 }) }),
    'GET /projects/7': project7,
  });
  await assert.rejects(createGitlab(makeConfig()).getMr(7, 12), /source_branch/);
});

// ---------- pollGitlab ----------

interface Inserted {
  kind: EventKind;
  dedupeKey: string;
  payload: unknown;
  status: string;
}

function fakeStore(options: { firstPoll?: boolean } = {}): { store: Store; inserted: Inserted[] } {
  const inserted: Inserted[] = [];
  const seen = new Set<string>();
  // Most tests start after the first poll, so the baseline is already taken.
  const cursors = new Map<string, string>(options.firstPoll ? [] : [['gitlab_baseline', '2026-01-01T00:00:00.000Z']]);
  const store = {
    getCursor: (key: string) => cursors.get(key) ?? null,
    setCursor: (key: string, value: string) => {
      cursors.set(key, value);
    },
    hasEvent: (dedupeKey: string) => seen.has(dedupeKey),
    insertEvent(kind: EventKind, dedupeKey: string, payload: unknown, status = 'new') {
      if (seen.has(dedupeKey)) return null;
      seen.add(dedupeKey);
      inserted.push({ kind, dedupeKey, payload, status });
      return { id: inserted.length, dedupeKey, kind, payload, status, attempts: 0, error: null, createdAt: '' };
    },
  } as unknown as Store;
  return { store, inserted };
}

function fakeGitlab(overrides: Partial<Gitlab>): Gitlab {
  return {
    me: async () => 'owner',
    listReviewMrs: async () => [],
    listMyMrs: async () => [],
    listUnresolvedThreads: async () => [],
    failedPipeline: async () => null,
    failedJobs: async () => [],
    listMentionTodos: async () => [],
    ...overrides,
  } as Gitlab;
}

function makeDeps(gitlab: Gitlab, store: Store, projects: string[] = []): { deps: Deps; logs: string[] } {
  const logs: string[] = [];
  const deps = {
    config: makeConfig(projects),
    store,
    gitlab,
    log: (message: string) => {
      logs.push(message);
    },
  } as unknown as Deps;
  return { deps, logs };
}

function thread(discussionId: string, notes: Array<[number, string]>): FeedbackThread {
  return { discussionId, notes: notes.map(([id, author]) => ({ id, author, body: 'b', file: null, line: null })) };
}

function todo(id: number, author: string, projectPath = 'group/sub/repo'): GitlabTodo {
  return {
    id,
    action: 'mentioned',
    targetType: 'Issue',
    projectId: 7,
    projectPath,
    iid: 3,
    targetTitle: 't',
    targetUrl: 'u',
    author,
    body: 'b',
  };
}

test('pollGitlab emits every event kind with the documented dedupe keys, once', async () => {
  const mine: MrRef = { ...mrRef, iid: 20, author: 'owner' };
  const waiting = thread('waiting', [[10, 'owner'], [31, 'bob']]);
  const answered = thread('answered', [[40, 'bob'], [99, 'owner']]);
  const job = { id: 100, name: 'unit', stage: 'test', webUrl: 'https://j/100', logTail: 'boom' };
  const jobDownloads: number[] = [];
  const gitlab = fakeGitlab({
    listReviewMrs: async () => [mrRef, { ...mrRef, iid: 13, author: 'owner' }],
    listMyMrs: async () => [mine],
    listUnresolvedThreads: async () => [waiting, answered, thread('second', [[25, 'carol']]), thread('empty', [])],
    failedPipeline: async () => ({ id: 55, webUrl: 'https://p/55' }),
    failedJobs: async (_mr, pipelineId) => {
      jobDownloads.push(pipelineId);
      return [job];
    },
    listMentionTodos: async () => [todo(8, 'bob'), todo(9, 'owner')],
  });
  const { store, inserted } = fakeStore();
  const { deps, logs } = makeDeps(gitlab, store);

  assert.equal(await pollGitlab(deps), 4);
  assert.deepEqual(
    inserted.map((event) => [event.kind, event.dedupeKey]),
    [
      ['review_requested', 'review:group/sub/repo!12@abc123'],
      ['mr_feedback', 'feedback:group/sub/repo!20:31'],
      ['mr_pipeline_failed', 'pipeline:group/sub/repo!20:55'],
      ['gitlab_mention', 'todo:8'],
    ],
  );
  assert.deepEqual(inserted[0]?.payload, { mr: mrRef });
  assert.deepEqual(inserted[1]?.payload, { mr: mine, threads: [waiting, thread('second', [[25, 'carol']])] });
  assert.deepEqual(inserted[2]?.payload, { mr: mine, pipelineId: 55, pipelineUrl: 'https://p/55', jobs: [job] });
  assert.deepEqual(inserted[3]?.payload, { todo: todo(8, 'bob') });

  assert.equal(await pollGitlab(deps), 0);
  assert.equal(inserted.length, 4);
  // The second poll saw the same failed pipeline and did not download its job traces again.
  assert.deepEqual(jobDownloads, [55]);
  assert.deepEqual(logs, []);
});

test('the first pollGitlab records existing items as skipped, and only later ones become work', async () => {
  const mine: MrRef = { ...mrRef, iid: 20, author: 'owner' };
  let todos = [todo(8, 'bob')];
  const jobDownloads: number[] = [];
  const gitlab = fakeGitlab({
    listReviewMrs: async () => [mrRef],
    listMyMrs: async () => [mine],
    listUnresolvedThreads: async () => [thread('old', [[31, 'bob']])],
    failedPipeline: async () => ({ id: 55, webUrl: 'https://p/55' }),
    failedJobs: async (_mr, pipelineId) => {
      jobDownloads.push(pipelineId);
      return [];
    },
    listMentionTodos: async () => todos,
  });
  const { store, inserted } = fakeStore({ firstPoll: true });
  const { deps, logs } = makeDeps(gitlab, store);

  assert.equal(await pollGitlab(deps), 0);
  assert.deepEqual(
    inserted.map((event) => [event.dedupeKey, event.status]),
    [
      ['review:group/sub/repo!12@abc123', 'skipped'],
      ['feedback:group/sub/repo!20:31', 'skipped'],
      ['pipeline:group/sub/repo!20:55', 'skipped'],
      ['todo:8', 'skipped'],
    ],
  );
  // Skipped pipelines need no job traces.
  assert.deepEqual(jobDownloads, []);
  assert.equal(logs.length, 1);

  todos = [todo(8, 'bob'), todo(9, 'carol')];
  assert.equal(await pollGitlab(deps), 1);
  assert.deepEqual(inserted.at(-1), { kind: 'gitlab_mention', dedupeKey: 'todo:9', payload: { todo: todo(9, 'carol') }, status: 'new' });
});

test('a first pollGitlab with a failed step takes the baseline again next time', async () => {
  let fail = true;
  const gitlab = fakeGitlab({
    listReviewMrs: async () => {
      if (fail) throw new Error('down');
      return [mrRef];
    },
  });
  const { store, inserted } = fakeStore({ firstPoll: true });
  assert.equal(await pollGitlab(makeDeps(gitlab, store).deps), 0);
  fail = false;
  assert.equal(await pollGitlab(makeDeps(gitlab, store).deps), 0);
  assert.deepEqual(inserted.map((event) => event.status), ['skipped']);
});

test('pollGitlab emits no feedback when the owner wrote the last note everywhere', async () => {
  const gitlab = fakeGitlab({
    listMyMrs: async () => [{ ...mrRef, author: 'owner' }],
    listUnresolvedThreads: async () => [thread('a', [[1, 'bob'], [2, 'owner']])],
  });
  const { store, inserted } = fakeStore();
  assert.equal(await pollGitlab(makeDeps(gitlab, store).deps), 0);
  assert.deepEqual(inserted, []);
});

test('pollGitlab does not go back to a handled thread when a newer thread stops waiting', async () => {
  const mine: MrRef = { ...mrRef, author: 'owner' };
  let threads = [thread('a', [[10, 'bob']]), thread('b', [[20, 'bob']])];
  const gitlab = fakeGitlab({ listMyMrs: async () => [mine], listUnresolvedThreads: async () => threads });
  const { store, inserted } = fakeStore();
  const { deps } = makeDeps(gitlab, store);

  assert.equal(await pollGitlab(deps), 1);
  // The owner answered thread b, or the reviewer resolved it. Thread a is unchanged.
  threads = [thread('a', [[10, 'bob']]), thread('b', [[20, 'bob'], [30, 'owner']])];
  assert.equal(await pollGitlab(deps), 0);
  threads = [thread('a', [[10, 'bob']])];
  assert.equal(await pollGitlab(deps), 0);
  threads = [thread('a', [[10, 'bob'], [40, 'bob']])];
  assert.equal(await pollGitlab(deps), 1);
  assert.deepEqual(
    inserted.map((event) => event.dedupeKey),
    ['feedback:group/sub/repo!12:20', 'feedback:group/sub/repo!12:40'],
  );
});

test('pollGitlab sends only the threads with a comment that no fix run has seen', async () => {
  const mine: MrRef = { ...mrRef, author: 'owner' };
  const a = thread('a', [[101, 'bob']]);
  const b = thread('b', [[102, 'bob']]);
  let threads = [a];
  const gitlab = fakeGitlab({ listMyMrs: async () => [mine], listUnresolvedThreads: async () => threads });
  const { store, inserted } = fakeStore();
  const { deps } = makeDeps(gitlab, store);

  assert.equal(await pollGitlab(deps), 1);
  // Thread a still has the reviewer's note last, because its reply is only a pending draft.
  threads = [a, b];
  assert.equal(await pollGitlab(deps), 1);
  const again = thread('a', [[101, 'bob'], [103, 'bob']]);
  threads = [again, b];
  assert.equal(await pollGitlab(deps), 1);
  assert.deepEqual(
    inserted.map((event) => [event.dedupeKey, event.payload]),
    [
      ['feedback:group/sub/repo!12:101', { mr: mine, threads: [a] }],
      ['feedback:group/sub/repo!12:102', { mr: mine, threads: [b] }],
      ['feedback:group/sub/repo!12:103', { mr: mine, threads: [again] }],
    ],
  );
});

test('pollGitlab catches up the cursor for a feedback event stored before the cursor existed', async () => {
  const mine: MrRef = { ...mrRef, author: 'owner' };
  let threads = [thread('a', [[10, 'bob']]), thread('b', [[20, 'bob']])];
  const gitlab = fakeGitlab({ listMyMrs: async () => [mine], listUnresolvedThreads: async () => threads });
  const { store, inserted } = fakeStore();
  store.insertEvent('mr_feedback', 'feedback:group/sub/repo!12:20', { mr: mine, threads });
  const { deps } = makeDeps(gitlab, store);

  assert.equal(await pollGitlab(deps), 0);
  threads = [thread('a', [[10, 'bob']])];
  assert.equal(await pollGitlab(deps), 0);
  assert.equal(inserted.length, 1);
});

test('pollGitlab stores no pipeline event without a failed job to read', async () => {
  let jobCalls = 0;
  const gitlab = fakeGitlab({
    listMyMrs: async () => [{ ...mrRef, author: 'owner' }],
    failedPipeline: async () => ({ id: 55, webUrl: 'u' }),
    failedJobs: async () => {
      jobCalls++;
      return [];
    },
  });
  const { store, inserted } = fakeStore();
  const { deps, logs } = makeDeps(gitlab, store);
  assert.equal(await pollGitlab(deps), 0);
  assert.deepEqual(inserted, []);
  assert.equal(jobCalls, 1);
  assert.deepEqual(logs, []);
});

test('pollGitlab skips the pipeline check for a fork MR', async () => {
  const gitlab = fakeGitlab({
    listMyMrs: async () => [{ ...mrRef, author: 'owner', fromFork: true }],
    failedPipeline: async () => {
      throw new Error('must not be called');
    },
    failedJobs: async () => {
      throw new Error('must not be called');
    },
  });
  const { store, inserted } = fakeStore();
  const { deps, logs } = makeDeps(gitlab, store);
  assert.equal(await pollGitlab(deps), 0);
  assert.deepEqual(inserted, []);
  assert.deepEqual(logs, []);
});

test('pollGitlab honours the projects allowlist', async () => {
  const asked: string[] = [];
  const gitlab = fakeGitlab({
    listReviewMrs: async () => [mrRef, { ...mrRef, projectPath: 'other/repo', iid: 1 }],
    listMyMrs: async () => [
      { ...mrRef, projectPath: 'other/repo', iid: 2, author: 'owner' },
      { ...mrRef, projectPath: 'group/x', iid: 3, author: 'owner' },
    ],
    listUnresolvedThreads: async (mr) => {
      asked.push(mr.projectPath);
      return [thread('a', [[5, 'bob']])];
    },
    listMentionTodos: async () => [todo(1, 'bob', 'other/repo'), todo(2, 'bob', 'group/sub/repo')],
  });
  const { store, inserted } = fakeStore();
  assert.equal(await pollGitlab(makeDeps(gitlab, store, ['group/']).deps), 3);
  assert.deepEqual(
    inserted.map((event) => event.dedupeKey),
    ['review:group/sub/repo!12@abc123', 'feedback:group/x!3:5', 'todo:2'],
  );
  assert.deepEqual(asked, ['group/x']);
});

test('pollGitlab keeps going when one MR or one list fails', async () => {
  const gitlab = fakeGitlab({
    listReviewMrs: async () => {
      throw new Error('review list down');
    },
    listMyMrs: async () => [
      { ...mrRef, iid: 1, author: 'owner' },
      { ...mrRef, iid: 2, author: 'owner' },
    ],
    listUnresolvedThreads: async (mr) => {
      if (mr.iid === 1) throw new Error('boom');
      return [thread('a', [[7, 'bob']])];
    },
    failedPipeline: async (mr) => (mr.iid === 1 ? { id: 70, webUrl: 'u' } : null),
    failedJobs: async () => [{ id: 100, name: 'unit', stage: 'test', webUrl: 'https://j/100', logTail: 'boom' }],
    listMentionTodos: async () => [todo(4, 'bob')],
  });
  const { store, inserted } = fakeStore();
  const { deps, logs } = makeDeps(gitlab, store);
  assert.equal(await pollGitlab(deps), 3);
  assert.deepEqual(
    inserted.map((event) => event.dedupeKey),
    ['pipeline:group/sub/repo!1:70', 'feedback:group/sub/repo!2:7', 'todo:4'],
  );
  assert.equal(logs.length, 2);
});

test('getMr reports a merged or closed MR as not open', async () => {
  for (const state of ['merged', 'closed']) {
    stubFetch({
      'GET /projects/7/merge_requests/12': () => ({ json: rawMr({ state }) }),
      'GET /projects/7': project7,
    });
    assert.equal((await createGitlab(makeConfig()).getMr(7, 12)).open, false);
  }
});
