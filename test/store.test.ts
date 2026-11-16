import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { afterEach, beforeEach, test } from 'node:test';
import { openStore } from '../src/store.ts';
import type { GitlabTodo, MrRef, ProposalDraft, Store } from '../src/types.ts';

let dir: string;
let dbPath: string;
let store: Store;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), 'standin-store-'));
  // A nested path checks that the store creates missing parent directories.
  dbPath = join(dir, 'state', 'standin.db');
  store = openStore(dbPath);
});

afterEach(() => {
  store.close();
  rmSync(dir, { recursive: true, force: true });
});

const mr: MrRef = {
  projectId: 7,
  projectPath: 'group/repo',
  iid: 12,
  title: 'Add retry',
  webUrl: 'https://gitlab.example/group/repo/-/merge_requests/12',
  sourceBranch: 'retry',
  targetBranch: 'main',
  headSha: 'abc123',
  author: 'someone',
  sshUrl: 'git@gitlab.example:group/repo.git',
  fromFork: false,
  open: true,
};

function todo(id: number): GitlabTodo {
  return {
    id,
    action: 'mentioned',
    targetType: 'Issue',
    projectId: 7,
    projectPath: 'group/repo',
    iid: 3,
    targetTitle: 'Flaky test',
    targetUrl: 'https://gitlab.example/group/repo/-/issues/3',
    author: 'someone',
    body: 'can you look?',
  };
}

function addEvent(n: number) {
  const event = store.insertEvent('gitlab_mention', `todo:${n}`, { todo: todo(n) });
  assert.ok(event);
  return event;
}

const SUBJECT = 'gitlab:group/repo!12';

const noteDraft: ProposalDraft = {
  kind: 'gitlab_note',
  subject: SUBJECT,
  title: 'Reply on !12',
  summary: 'Answers the question.',
  url: mr.webUrl,
  payload: {
    target: { projectId: 7, kind: 'merge_requests', iid: 12 },
    discussionId: null,
    todoId: 5,
    body: 'first draft',
  },
};

const approveDraft: ProposalDraft = {
  kind: 'mr_approve',
  subject: SUBJECT,
  title: 'Approve !12',
  summary: 'No findings.',
  url: mr.webUrl,
  payload: { mr, sha: 'abc123' },
  needsApproval: true,
};

test('insertEvent stores the event and returns null for a duplicate dedupe key', () => {
  const first = store.insertEvent('review_requested', 'review:group/repo!12@abc123', { mr });
  assert.ok(first);
  assert.equal(first.kind, 'review_requested');
  assert.equal(first.dedupeKey, 'review:group/repo!12@abc123');
  assert.equal(first.status, 'new');
  assert.equal(first.attempts, 0);
  assert.equal(first.error, null);
  assert.deepEqual(first.payload, { mr });
  assert.equal(new Date(first.createdAt).toISOString(), first.createdAt);

  assert.equal(store.insertEvent('review_requested', 'review:group/repo!12@abc123', { mr }), null);

  // Only one event exists, so the second claim finds nothing.
  assert.equal(store.claimNextEvent()?.id, first.id);
  assert.equal(store.claimNextEvent(), null);
});

test('claimNextEvent takes events oldest first and marks them processing', () => {
  const a = addEvent(1);
  const b = addEvent(2);

  const first = store.claimNextEvent();
  assert.equal(first?.id, a.id);
  assert.equal(first?.status, 'processing');
  assert.deepEqual(first?.payload, { todo: todo(1) });
  assert.equal(store.claimNextEvent()?.id, b.id);
  assert.equal(store.claimNextEvent(), null);
});

test('requeueProcessingEvents returns only unfinished events to the queue', () => {
  const a = addEvent(1);
  const b = addEvent(2);
  const c = addEvent(3);
  store.claimNextEvent();
  store.claimNextEvent();
  store.claimNextEvent();
  store.finishEvent(a.id, 'done');
  store.finishEvent(b.id, 'failed', 'boom');

  store.requeueProcessingEvents();

  const again = store.claimNextEvent();
  assert.equal(again?.id, c.id);
  assert.equal(store.claimNextEvent(), null);
});

test('hasEvent and countEvents see events in every status', () => {
  assert.equal(store.hasEvent('todo:1'), false);
  assert.equal(store.countEvents('new'), 0);
  const a = addEvent(1);
  addEvent(2);
  addEvent(3);
  assert.equal(store.countEvents('new'), 3);

  store.claimNextEvent();
  store.finishEvent(a.id, 'done');
  store.claimNextEvent();
  assert.equal(store.hasEvent('todo:1'), true);
  assert.equal(store.hasEvent('todo:4'), false);
  assert.deepEqual(
    (['new', 'processing', 'done', 'failed'] as const).map((status) => store.countEvents(status)),
    [1, 1, 1, 0],
  );
});

test('retryEvent puts one processing event back and counts the try', () => {
  const a = addEvent(1);
  const b = addEvent(2);
  store.claimNextEvent();
  store.claimNextEvent();

  store.retryEvent(a.id);
  const again = store.claimNextEvent();
  assert.equal(again?.id, a.id);
  assert.equal(again?.attempts, 1);
  assert.equal(store.claimNextEvent(), null);

  // requeueProcessingEvents is the crash and budget path. It does not count as a try.
  store.requeueProcessingEvents();
  assert.deepEqual([store.claimNextEvent(), store.claimNextEvent()].map((e) => [e?.id, e?.attempts]), [[a.id, 1], [b.id, 0]]);

  // A finished event is not brought back.
  store.finishEvent(b.id, 'failed', 'boom');
  store.retryEvent(b.id);
  assert.equal(store.countEvents('new'), 0);
});

test('a database from before the attempts counter is upgraded on open', () => {
  store.close();
  const legacyPath = join(dir, 'legacy.db');
  const legacy = new DatabaseSync(legacyPath);
  legacy.exec(`CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT, dedupe_key TEXT NOT NULL, kind TEXT NOT NULL, payload TEXT NOT NULL,
    status TEXT NOT NULL, error TEXT, created_at TEXT NOT NULL)`);
  legacy
    .prepare(`INSERT INTO events (dedupe_key, kind, payload, status, created_at) VALUES (?, 'gitlab_mention', ?, 'new', ?)`)
    .run('todo:1', JSON.stringify({ todo: todo(1) }), new Date().toISOString());
  legacy.close();

  store = openStore(legacyPath);
  const event = store.claimNextEvent();
  assert.equal(event?.dedupeKey, 'todo:1');
  assert.equal(event?.attempts, 0);
});

test('finishEvent records the status and error', () => {
  const a = addEvent(1);
  store.claimNextEvent();
  store.finishEvent(a.id, 'failed', 'boom');

  const db = new DatabaseSync(dbPath);
  const row = db.prepare('SELECT status, error FROM events WHERE id = ?').get(a.id);
  db.close();
  assert.deepEqual({ ...row }, { status: 'failed', error: 'boom' });
});

test('insertProposal round-trips the draft through getProposal', () => {
  const event = addEvent(1);
  const created = store.insertProposal(event.id, approveDraft, 'ask', 'pending');

  assert.equal(created.eventId, event.id);
  assert.equal(created.status, 'pending');
  assert.equal(created.policy, 'ask');
  assert.equal(created.slackChannel, null);
  assert.equal(created.slackTs, null);
  assert.equal(created.result, null);
  assert.equal(created.needsApproval, true);
  assert.deepEqual(created.payload, { mr, sha: 'abc123' });
  assert.deepEqual(store.getProposal(created.id), created);

  // A draft without the flag must come back without it, not as false.
  const plain = store.insertProposal(event.id, noteDraft, 'auto', 'approved');
  assert.equal('needsApproval' in plain, false);

  assert.equal(store.getProposal(9999), null);
});

test('transitionProposal changes status once and refuses a repeat', () => {
  const event = addEvent(1);
  const p = store.insertProposal(event.id, noteDraft, 'ask', 'pending');

  assert.equal(store.transitionProposal(p.id, 'pending', 'approved'), true);
  assert.equal(store.transitionProposal(p.id, 'pending', 'approved'), false);
  assert.equal(store.transitionProposal(p.id, 'pending', 'rejected'), false);
  assert.equal(store.getProposal(p.id)?.status, 'approved');

  assert.equal(store.transitionProposal(p.id, 'approved', 'executed', 'posted'), true);
  const done = store.getProposal(p.id);
  assert.equal(done?.status, 'executed');
  assert.equal(done?.result, 'posted');

  assert.equal(store.transitionProposal(9999, 'pending', 'approved'), false);
});

test('transitionProposal keeps an earlier result when none is given', () => {
  const event = addEvent(1);
  const p = store.insertProposal(event.id, noteDraft, 'auto', 'approved');
  store.transitionProposal(p.id, 'approved', 'failed', 'network error');
  store.transitionProposal(p.id, 'failed', 'approved');
  assert.equal(store.getProposal(p.id)?.result, 'network error');
});

test('setProposalBody edits only pending proposals that have a body', () => {
  const event = addEvent(1);
  const note = store.insertProposal(event.id, noteDraft, 'ask', 'pending');
  const tricky = 'edited "text" with \'quotes\'\nand a second line';
  store.setProposalBody(note.id, tricky);
  const edited = store.getProposal(note.id);
  assert.ok(edited?.kind === 'gitlab_note');
  assert.equal(edited.payload.body, tricky);
  // The rest of the payload is untouched.
  assert.equal(edited.payload.todoId, 5);
  assert.deepEqual(edited.payload.target, { projectId: 7, kind: 'merge_requests', iid: 12 });

  // mr_approve has no body field, so the edit must not add one.
  const approve = store.insertProposal(event.id, approveDraft, 'ask', 'pending');
  store.setProposalBody(approve.id, 'sneaky');
  assert.deepEqual(store.getProposal(approve.id)?.payload, { mr, sha: 'abc123' });

  // Once the proposal has left "pending" the text is frozen.
  store.transitionProposal(note.id, 'pending', 'approved');
  store.setProposalBody(note.id, 'too late');
  const frozen = store.getProposal(note.id);
  assert.ok(frozen?.kind === 'gitlab_note');
  assert.equal(frozen.payload.body, tricky);
});

test('setProposalSlackMessage and listProposals', () => {
  const event = addEvent(1);
  const a = store.insertProposal(event.id, noteDraft, 'ask', 'pending');
  const b = store.insertProposal(event.id, approveDraft, 'ask', 'pending');
  const c = store.insertProposal(event.id, noteDraft, 'auto', 'approved');

  store.setProposalSlackMessage(a.id, 'D123', '1700000000.000100');
  const withMessage = store.getProposal(a.id);
  assert.equal(withMessage?.slackChannel, 'D123');
  assert.equal(withMessage?.slackTs, '1700000000.000100');

  assert.deepEqual(
    store.listProposals('pending').map((p) => p.id),
    [a.id, b.id],
  );
  assert.deepEqual(
    store.listProposals('approved').map((p) => p.id),
    [c.id],
  );
  assert.deepEqual(store.listProposals('executed'), []);
});

test('countProposals matches kind and subject and skips rejected proposals', () => {
  const event = addEvent(1);
  assert.equal(store.countProposals('gitlab_note', SUBJECT), 0);

  const a = store.insertProposal(event.id, noteDraft, 'ask', 'pending');
  store.insertProposal(event.id, noteDraft, 'auto', 'approved');
  const failed = store.insertProposal(event.id, noteDraft, 'auto', 'approved');
  store.transitionProposal(failed.id, 'approved', 'failed', 'boom');
  store.insertProposal(event.id, { ...noteDraft, subject: 'gitlab:group/other!1' }, 'ask', 'pending');
  store.insertProposal(event.id, approveDraft, 'ask', 'pending');

  assert.equal(store.countProposals('gitlab_note', SUBJECT), 3);
  assert.equal(store.countProposals('mr_approve', SUBJECT), 1);
  assert.equal(store.countProposals('mr_push_fix', SUBJECT), 0);

  store.transitionProposal(a.id, 'pending', 'rejected');
  assert.equal(store.countProposals('gitlab_note', SUBJECT), 2);
});

test('cursors are null until set and can be overwritten', () => {
  assert.equal(store.getCursor('slack'), null);
  store.setCursor('slack', '100');
  store.setCursor('gitlab', 'a');
  assert.equal(store.getCursor('slack'), '100');
  store.setCursor('slack', '200');
  assert.equal(store.getCursor('slack'), '200');
  assert.equal(store.getCursor('gitlab'), 'a');
});

test('agentRunsLastDay counts only runs from the last 24 hours', () => {
  assert.equal(store.agentRunsLastDay(), 0);
  store.recordAgentRun('review', 0.42);
  store.recordAgentRun('slack-poll', 0.01);

  // Backdated rows go in through a second connection, because the store only writes "now".
  const db = new DatabaseSync(dbPath);
  const insert = db.prepare('INSERT INTO agent_runs (label, cost_usd, created_at) VALUES (?, ?, ?)');
  const hour = 60 * 60 * 1000;
  insert.run('old', 1, new Date(Date.now() - 25 * hour).toISOString());
  insert.run('recent', 1, new Date(Date.now() - 23 * hour).toISOString());
  db.close();

  assert.equal(store.agentRunsLastDay(), 3);
});

test('state survives a reopen and the journal is in WAL mode', () => {
  const event = addEvent(1);
  const p = store.insertProposal(event.id, noteDraft, 'ask', 'pending');
  store.setCursor('k', 'v');
  store.close();

  store = openStore(dbPath);
  assert.deepEqual(store.getProposal(p.id)?.payload, noteDraft.payload);
  assert.equal(store.getCursor('k'), 'v');
  assert.equal(store.insertEvent('gitlab_mention', 'todo:1', { todo: todo(1) }), null);
  assert.equal(store.claimNextEvent()?.id, event.id);

  const db = new DatabaseSync(dbPath);
  const mode = db.prepare('PRAGMA journal_mode').get();
  db.close();
  assert.equal(mode?.journal_mode, 'wal');
});

test('failInterruptedEvents fails only processing events that already have a proposal', () => {
  const withProposal = addEvent(1);
  const handlerOnly = addEvent(2);
  const done = addEvent(3);
  const queued = addEvent(4);
  store.claimNextEvent();
  store.claimNextEvent();
  store.claimNextEvent();
  const draft: ProposalDraft = {
    kind: 'mr_approve',
    subject: 'gitlab:group/repo!12',
    title: 'Approve',
    summary: 'Clean',
    url: mr.webUrl,
    payload: { mr, sha: 'abc123' },
  };
  store.insertProposal(withProposal.id, draft, 'ask', 'pending');
  store.insertProposal(done.id, draft, 'auto', 'executed');
  store.finishEvent(done.id, 'done');

  const failed = store.failInterruptedEvents('interrupted by restart');
  assert.deepEqual(failed.map((e) => [e.id, e.status, e.error]), [[withProposal.id, 'failed', 'interrupted by restart']]);
  assert.equal(store.countEvents('done'), 1);

  store.requeueProcessingEvents();
  assert.deepEqual([store.claimNextEvent()?.id, store.claimNextEvent()?.id, store.claimNextEvent()], [handlerOnly.id, queued.id, null]);
});
