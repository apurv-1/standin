import { mkdirSync } from 'node:fs';
import { dirname } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import type {
  ActionKind,
  EventKind,
  EventPayloads,
  Policy,
  Proposal,
  ProposalDraft,
  ProposalStatus,
  StandinEvent,
  Store,
} from './types.ts';

const SCHEMA = `
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  dedupe_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  payload TEXT NOT NULL,
  status TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS events_dedupe_key ON events (dedupe_key);
CREATE INDEX IF NOT EXISTS events_status ON events (status, id);

CREATE TABLE IF NOT EXISTS proposals (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id INTEGER NOT NULL REFERENCES events (id),
  kind TEXT NOT NULL,
  subject TEXT NOT NULL,
  title TEXT NOT NULL,
  summary TEXT NOT NULL,
  url TEXT NOT NULL,
  payload TEXT NOT NULL,
  needs_approval INTEGER,
  policy TEXT NOT NULL,
  status TEXT NOT NULL,
  slack_channel TEXT,
  slack_ts TEXT,
  result TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS proposals_status ON proposals (status, id);
CREATE INDEX IF NOT EXISTS proposals_subject ON proposals (kind, subject);

CREATE TABLE IF NOT EXISTS agent_runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  label TEXT NOT NULL,
  cost_usd REAL NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_runs_created_at ON agent_runs (created_at);

CREATE TABLE IF NOT EXISTS cursors (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
`;

const DAY_MS = 24 * 60 * 60 * 1000;

type Row = Record<string, unknown>;

function now(): string {
  return new Date().toISOString();
}

// The casts below are sound because only this module writes these tables,
// and it only writes values that already passed the typed method signatures.
function toEvent(row: Row): StandinEvent {
  return {
    id: row.id as number,
    dedupeKey: row.dedupe_key as string,
    kind: row.kind as EventKind,
    payload: JSON.parse(row.payload as string),
    status: row.status as StandinEvent['status'],
    attempts: row.attempts as number,
    error: row.error as string | null,
    createdAt: row.created_at as string,
  } as StandinEvent;
}

function toProposal(row: Row): Proposal {
  const proposal = {
    id: row.id as number,
    eventId: row.event_id as number,
    kind: row.kind as ActionKind,
    subject: row.subject as string,
    title: row.title as string,
    summary: row.summary as string,
    url: row.url as string,
    payload: JSON.parse(row.payload as string),
    status: row.status as ProposalStatus,
    policy: row.policy as Policy,
    slackChannel: row.slack_channel as string | null,
    slackTs: row.slack_ts as string | null,
    result: row.result as string | null,
    createdAt: row.created_at as string,
  } as Proposal;
  if (row.needs_approval !== null) proposal.needsApproval = row.needs_approval === 1;
  return proposal;
}

export function openStore(dbPath: string): Store {
  if (dbPath !== ':memory:') mkdirSync(dirname(dbPath), { recursive: true });
  const db = new DatabaseSync(dbPath);
  // The CLI may read the database while the daemon writes, so wait for locks instead of failing.
  db.exec('PRAGMA busy_timeout = 5000');
  db.exec('PRAGMA journal_mode = WAL');
  db.exec('PRAGMA foreign_keys = ON');
  db.exec(SCHEMA);
  // A database created before events had an attempts counter.
  if (!db.prepare('PRAGMA table_info(events)').all().some((column) => column.name === 'attempts')) {
    db.exec('ALTER TABLE events ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0');
  }

  const insertEvent = db.prepare(
    `INSERT OR IGNORE INTO events (dedupe_key, kind, payload, status, created_at)
     VALUES (?, ?, ?, ?, ?) RETURNING *`,
  );
  // One statement, so two claimers can never take the same event.
  const claimEvent = db.prepare(
    `UPDATE events SET status = 'processing'
     WHERE id = (SELECT id FROM events WHERE status = 'new' ORDER BY id LIMIT 1)
     RETURNING *`,
  );
  const finishEvent = db.prepare('UPDATE events SET status = ?, error = ? WHERE id = ?');
  const requeueEvents = db.prepare(`UPDATE events SET status = 'new' WHERE status = 'processing'`);
  const failInterrupted = db.prepare(
    `UPDATE events SET status = 'failed', error = ?
     WHERE status = 'processing' AND EXISTS (SELECT 1 FROM proposals WHERE proposals.event_id = events.id)
     RETURNING *`,
  );
  const retryEvent = db.prepare(
    `UPDATE events SET status = 'new', attempts = attempts + 1 WHERE id = ? AND status = 'processing'`,
  );
  const hasEvent = db.prepare('SELECT 1 FROM events WHERE dedupe_key = ?');
  const countEvents = db.prepare('SELECT COUNT(*) AS n FROM events WHERE status = ?');

  const insertProposal = db.prepare(
    `INSERT INTO proposals
       (event_id, kind, subject, title, summary, url, payload, needs_approval, policy, status, created_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING *`,
  );
  const getProposal = db.prepare('SELECT * FROM proposals WHERE id = ?');
  // The status check lives in the WHERE clause so that only one of two racing callers wins.
  const transitionProposal = db.prepare(
    'UPDATE proposals SET status = ?, result = COALESCE(?, result) WHERE id = ? AND status = ?',
  );
  const setProposalBody = db.prepare(
    `UPDATE proposals SET payload = json_set(payload, '$.body', ?)
     WHERE id = ? AND status = 'pending' AND json_type(payload, '$.body') IS NOT NULL`,
  );
  const setProposalSlack = db.prepare('UPDATE proposals SET slack_channel = ?, slack_ts = ? WHERE id = ?');
  const listProposals = db.prepare('SELECT * FROM proposals WHERE status = ? ORDER BY id');
  const countProposals = db.prepare(
    `SELECT COUNT(*) AS n FROM proposals WHERE kind = ? AND subject = ? AND status != 'rejected'`,
  );

  const insertAgentRun = db.prepare('INSERT INTO agent_runs (label, cost_usd, created_at) VALUES (?, ?, ?)');
  const countAgentRuns = db.prepare('SELECT COUNT(*) AS n FROM agent_runs WHERE created_at > ?');

  const getCursor = db.prepare('SELECT value FROM cursors WHERE key = ?');
  const setCursor = db.prepare(
    'INSERT INTO cursors (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value',
  );

  return {
    insertEvent<K extends EventKind>(kind: K, dedupeKey: string, payload: EventPayloads[K], status: 'new' | 'skipped' = 'new') {
      // INSERT OR IGNORE returns no row when the dedupe key already exists.
      const row = insertEvent.get(dedupeKey, kind, JSON.stringify(payload), status, now());
      return row ? toEvent(row) : null;
    },
    hasEvent(dedupeKey) {
      return hasEvent.get(dedupeKey) !== undefined;
    },
    countEvents(status) {
      return (countEvents.get(status) as Row).n as number;
    },
    claimNextEvent() {
      const row = claimEvent.get();
      return row ? toEvent(row) : null;
    },
    finishEvent(id, status, error) {
      finishEvent.run(status, error ?? null, id);
    },
    failInterruptedEvents(error) {
      return failInterrupted.all(error).map(toEvent);
    },
    requeueProcessingEvents() {
      requeueEvents.run();
    },
    retryEvent(id) {
      retryEvent.run(id);
    },

    insertProposal(eventId: number, draft: ProposalDraft, policy: Policy, status: ProposalStatus) {
      const needsApproval = draft.needsApproval === undefined ? null : draft.needsApproval ? 1 : 0;
      const row = insertProposal.get(
        eventId,
        draft.kind,
        draft.subject,
        draft.title,
        draft.summary,
        draft.url,
        JSON.stringify(draft.payload),
        needsApproval,
        policy,
        status,
        now(),
      );
      return toProposal(row as Row);
    },
    getProposal(id) {
      const row = getProposal.get(id);
      return row ? toProposal(row) : null;
    },
    transitionProposal(id, from, to, result) {
      return transitionProposal.run(to, result ?? null, id, from).changes === 1;
    },
    setProposalBody(id, body) {
      setProposalBody.run(body, id);
    },
    setProposalSlackMessage(id, channel, ts) {
      setProposalSlack.run(channel, ts, id);
    },
    listProposals(status) {
      return listProposals.all(status).map(toProposal);
    },
    countProposals(kind, subject) {
      return (countProposals.get(kind, subject) as Row).n as number;
    },

    recordAgentRun(label, costUsd) {
      insertAgentRun.run(label, costUsd, now());
    },
    agentRunsLastDay() {
      // ISO timestamps in UTC sort the same way as the instants they name.
      const cutoff = new Date(Date.now() - DAY_MS).toISOString();
      return (countAgentRuns.get(cutoff) as Row).n as number;
    },

    getCursor(key) {
      const row = getCursor.get(key);
      return row ? (row.value as string) : null;
    },
    setCursor(key, value) {
      setCursor.run(key, value);
    },
    close() {
      db.close();
    },
  };
}
