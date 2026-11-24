//! SQLite state.
//!
//! Owner: the store engineer.
//! Implements `traits::Store` with `SqliteStore`.
//!
//! Tables (schema version 2, created by `migrate`):
//! - `conversations`: one row per `ConversationKey`, with lane, top trust, promoted flag, state,
//!   `due_at`, the session as JSON, the card ref, and times. Work waits here, not in memory.
//! - `events`: one row per `EventKey` (unique), with kind, conversation, trust, sender and payload
//!   as JSON, status, attempts, error, and times.
//! - `proposals`: the stored `Proposal`s, draft and prepared change as JSON. Status changes go
//!   through `transition_proposal` only, which is a compare-and-set.
//! - `proposal_events`: which events each proposal answers, in the caller's order.
//! - `cursors`: key and value text, for poll positions and the first-poll baseline flags.
//! - `cache`: context pack pieces by key and version.
//! - `runs`: one `RunRecord` per Claude run, for the daily caps.
//! - `audit`: append-only. No UPDATE or DELETE statement ever touches it, and two triggers reject
//!   any that tries.
//! - `pruned_event_keys` (version 2): the key of every event `prune_before` deleted. GitLab lists
//!   a pending todo or a failed pipeline on every poll, and only its event key says it was seen,
//!   so the key outlives the event. Never pruned.
//!
//! `prune_before` deletes idle conversations, with their events and proposals, and runs and cache
//! entries, once standin has received nothing for them for `limits.retention_days`. An event's
//! own time can be far older than when standin received it, as for the first poll's baseline,
//! so the receive time decides. The audit table is kept forever.
//!
//! Rules ported from v1 `src/store.ts`:
//! - Times are stored as RFC 3339 UTC text with nine fraction digits. Every stored time has the
//!   same width, so comparing the text compares the instants.
//! - Every multi-step change runs in one immediate transaction, so two workers or two processes
//!   never claim the same conversation or half-apply a change.
//! - WAL mode, `foreign_keys = ON`, `busy_timeout` of 5 seconds, because the CLI reads the
//!   database while the daemon writes it.
//! - At startup, an interrupted event that already has a proposal is failed instead of requeued,
//!   because its actions may already have run. Running it again could repeat them.
//! - The database file is created with mode 0600.
//!
//! Rules this module adds for v2:
//! - One card per conversation: a new `Pending` proposal supersedes the `Pending` proposals of
//!   older runs in the same conversation. Proposals from the same run share one card.
//! - A session is only stored on a conversation of the same lane, so a research session can never
//!   be resumed in the owner lane after a promotion.
//! - A promotion covers one unit of work. `promote` stores the owner's promote event and moves the
//!   conversation to the owner lane in one transaction. When the run holding that event ends, the
//!   conversation goes back to the research lane and its owner lane session is dropped. A promote
//!   event never raises the conversation's top trust.
//! - A database written by standin v1 is refused, not changed, because v1 may still be running
//!   on it.

use std::fmt::Debug;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::model::*;
use crate::traits::{Store, StoreError};

/// The schema version `migrate` brings a database to.
pub const SCHEMA_VERSION: u32 = 2;

/// How long a statement waits for another connection's lock before it fails.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The error stored on events that a crash interrupted after they produced proposals.
pub const INTERRUPTED: &str = "interrupted by restart";

/// The result stored on a pending proposal that a newer run replaced.
pub const SUPERSEDED: &str = "replaced by a newer version";

/// One entry per schema version. Entry `n` upgrades a database from version `n` to `n + 1`.
/// Never edit an entry that has shipped; add a new one.
const MIGRATIONS: &[&str] = &[SCHEMA_V1, SCHEMA_V2];

const SCHEMA_V1: &str = r#"
CREATE TABLE conversations (
  key TEXT PRIMARY KEY,
  dm_channel TEXT,
  lane TEXT NOT NULL,
  top_trust TEXT NOT NULL,
  promoted INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,
  due_at TEXT,
  session TEXT,
  card TEXT,
  last_event_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX conversations_due ON conversations (state, due_at);
CREATE INDEX conversations_dm ON conversations (dm_channel, last_event_at);

CREATE TABLE events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  key TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL,
  conversation TEXT NOT NULL REFERENCES conversations (key),
  trust TEXT NOT NULL,
  sender TEXT NOT NULL,
  payload TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  received_at TEXT NOT NULL,
  status TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  error TEXT
);
CREATE INDEX events_conversation ON events (conversation, status, id);
CREATE INDEX events_status ON events (status);

CREATE TABLE proposals (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conversation TEXT NOT NULL REFERENCES conversations (key),
  run_id TEXT NOT NULL,
  lane TEXT NOT NULL,
  requested_by TEXT NOT NULL,
  trust TEXT NOT NULL,
  action TEXT NOT NULL,
  draft TEXT NOT NULL,
  prepared TEXT,
  decision TEXT NOT NULL,
  reason TEXT NOT NULL,
  version INTEGER NOT NULL,
  status TEXT NOT NULL,
  result TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL
);
CREATE INDEX proposals_status ON proposals (status, id);
CREATE INDEX proposals_conversation ON proposals (conversation, status, id);

CREATE TABLE proposal_events (
  proposal_id INTEGER NOT NULL REFERENCES proposals (id),
  event_id INTEGER NOT NULL REFERENCES events (id),
  position INTEGER NOT NULL,
  PRIMARY KEY (proposal_id, event_id)
) WITHOUT ROWID;
CREATE INDEX proposal_events_event ON proposal_events (event_id);

CREATE TABLE cursors (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE cache (
  key TEXT PRIMARY KEY,
  version TEXT NOT NULL,
  value TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE runs (
  run_id TEXT PRIMARY KEY,
  conversation TEXT NOT NULL,
  lane TEXT NOT NULL,
  model TEXT NOT NULL,
  session_id TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT NOT NULL,
  cost_usd REAL NOT NULL,
  ok INTEGER NOT NULL,
  error TEXT,
  bridge_calls INTEGER NOT NULL
);
CREATE INDEX runs_finished_at ON runs (finished_at);

CREATE TABLE audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at TEXT NOT NULL,
  proposal_id INTEGER,
  action TEXT NOT NULL,
  target TEXT NOT NULL,
  approver TEXT NOT NULL,
  outcome TEXT NOT NULL,
  detail TEXT NOT NULL
);
CREATE TRIGGER audit_no_update BEFORE UPDATE ON audit
BEGIN SELECT RAISE(ABORT, 'the audit table is append-only'); END;
CREATE TRIGGER audit_no_delete BEFORE DELETE ON audit
BEGIN SELECT RAISE(ABORT, 'the audit table is append-only'); END;
"#;

const SCHEMA_V2: &str = r#"
CREATE TABLE pruned_event_keys (
  key TEXT PRIMARY KEY
) WITHOUT ROWID;
"#;

const EVENT_COLS: &str = "id, key, conversation, trust, sender, payload, occurred_at, received_at, status, attempts, error";

const CONVERSATION_COLS: &str =
    "key, lane, top_trust, promoted, state, due_at, session, card, last_event_at, created_at";

const PROPOSAL_COLS: &str = "id, conversation, run_id, lane, requested_by, trust, draft, prepared, \
     decision, reason, version, status, result, created_at, expires_at";

const AUDIT_COLS: &str = "at, proposal_id, action, target, approver, outcome, detail";

/// The SQLite store. Holds one connection; the daemon is single-threaded.
pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    /// Opens or creates the database at `path` and migrates it.
    ///
    /// Missing parent directories are created. A new database file gets mode 0600, and an
    /// existing one is tightened to 0600, because it holds message text and proposals.
    pub fn open(path: &Path) -> Result<SqliteStore, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        create_private_file(path)?;
        let conn = Connection::open(path)?;
        Self::configure(&conn)?;
        Self::migrate(&conn)?;
        Ok(SqliteStore { conn })
    }

    /// An in-memory database, migrated. For tests in any module.
    pub fn open_in_memory() -> Result<SqliteStore, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::configure(&conn)?;
        Self::migrate(&conn)?;
        Ok(SqliteStore { conn })
    }

    fn configure(conn: &Connection) -> Result<(), StoreError> {
        // The CLI may read the database while the daemon writes, so wait for locks instead of failing.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // `journal_mode` answers with the mode it set, so it is read as a query. An in-memory
        // database answers "memory", which is fine.
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // NORMAL is safe in WAL mode: a power loss can lose the last commits, never corrupt.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(())
    }

    /// Creates or upgrades the schema to `SCHEMA_VERSION`.
    ///
    /// Each step runs in its own immediate transaction and re-reads the version inside it, so two
    /// processes opening the same new database at once do not both apply a step.
    fn migrate(conn: &Connection) -> Result<(), StoreError> {
        for (from, sql) in MIGRATIONS.iter().enumerate() {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let version = schema_version(&tx)?;
            if version > SCHEMA_VERSION {
                return Err(StoreError::Corrupt(format!(
                    "the database has schema version {version}, newer than this standin \
                     understands ({SCHEMA_VERSION}); upgrade standin"
                )));
            }
            if version == 0 && has_foreign_tables(&tx)? {
                return Err(StoreError::Corrupt(
                    "the database holds tables standin v2 did not create, most likely from \
                     standin v1; give v2 its own state directory"
                        .to_owned(),
                ));
            }
            let target = from as u32 + 1;
            if version >= target {
                continue;
            }
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", target)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn immediate(&self) -> Result<Transaction<'_>, StoreError> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        )?)
    }

    /// Puts claimed events back to `New`, adds `attempts` to their count, and makes the
    /// conversation due again at `retry_at`.
    fn put_back(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        retry_at: Timestamp,
        attempts: u32,
    ) -> Result<(), StoreError> {
        let tx = self.immediate()?;
        let key = conversation.to_string();
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE events SET status = 'new', attempts = attempts + ?3
                 WHERE id = ?1 AND conversation = ?2 AND status = 'processing'",
            )?;
            for id in event_ids {
                stmt.execute(params![id, key, attempts])?;
            }
        }
        settle_conversation(&tx, &key, Some(retry_at))?;
        tx.commit()?;
        Ok(())
    }
}

/// Marks the `Pending` proposals of the conversation that other runs made as `Superseded`.
fn supersede_others(conn: &Connection, key: &str, run_id: &str) -> Result<usize, StoreError> {
    Ok(conn.execute(
        "UPDATE proposals SET status = 'superseded', result = COALESCE(result, ?3)
         WHERE conversation = ?1 AND status = 'pending' AND run_id != ?2",
        params![key, run_id, SUPERSEDED],
    )?)
}

/// Creates the file with mode 0600 when it does not exist, and tightens it when it does.
#[cfg(unix)]
fn create_private_file(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

fn schema_version(conn: &Connection) -> Result<u32, StoreError> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    u32::try_from(version).map_err(|_| StoreError::Corrupt(format!("schema version {version}")))
}

/// True when the database already has tables but no schema version, which v2 never leaves behind.
fn has_foreign_tables(conn: &Connection) -> Result<bool, StoreError> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

// ---------------------------------------------------------------------------------------------
// Value conversions
// ---------------------------------------------------------------------------------------------

/// Stored form of a time. Nine fraction digits keep every value the same width, so text order is
/// time order, and keep the full precision of `Timestamp`.
fn ts(t: Timestamp) -> String {
    t.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(text: &str) -> Result<Timestamp, StoreError> {
    DateTime::parse_from_rfc3339(text)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| StoreError::Corrupt(format!("bad time {text:?}")))
}

/// The serde name of a unit enum variant, for example `EventStatus::New` -> "new". The SQL in this
/// file uses these names as literals; a test checks they match.
fn name<T: Serialize + Debug>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        _ => Err(StoreError::Corrupt(format!("{value:?} has no text form"))),
    }
}

fn from_name<T: DeserializeOwned>(text: &str, what: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .map_err(|_| StoreError::Corrupt(format!("unknown {what} {text:?}")))
}

fn from_json<T: DeserializeOwned>(text: &str, what: &str) -> Result<T, StoreError> {
    serde_json::from_str(text).map_err(|e| StoreError::Corrupt(format!("bad {what} JSON: {e}")))
}

fn to_u32(value: i64, what: &str) -> Result<u32, StoreError> {
    u32::try_from(value).map_err(|_| StoreError::Corrupt(format!("{what} out of range: {value}")))
}

fn to_u64(value: i64, what: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::Corrupt(format!("{what} out of range: {value}")))
}

fn limit(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// A cost the daily cap can trust: never negative, never NaN. A negative cost would make room
/// under the cap that was never there, and SQLite cannot store NaN in a NOT NULL column.
fn sane_cost(cost: f64) -> f64 {
    if cost.is_nan() || cost < 0.0 {
        0.0
    } else {
        cost
    }
}

/// The lane a conversation runs in: the owner lane for owner work or while a promotion waits or
/// runs.
fn lane_for(top_trust: Trust, promoted: bool) -> Lane {
    if promoted {
        Lane::Owner
    } else {
        top_trust.lane()
    }
}

fn dm_channel(key: &ConversationKey) -> Option<&str> {
    match key {
        ConversationKey::OwnerDm { channel, .. } => Some(channel),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Row readers
// ---------------------------------------------------------------------------------------------

fn event_from_row(row: &Row<'_>) -> Result<Event, StoreError> {
    let conversation: String = row.get(2)?;
    Ok(Event {
        id: row.get(0)?,
        key: EventKey(row.get(1)?),
        conversation: conversation
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("{e}")))?,
        trust: from_name(&row.get::<_, String>(3)?, "trust")?,
        sender: from_json(&row.get::<_, String>(4)?, "sender")?,
        payload: from_json(&row.get::<_, String>(5)?, "payload")?,
        occurred_at: parse_ts(&row.get::<_, String>(6)?)?,
        received_at: parse_ts(&row.get::<_, String>(7)?)?,
        status: from_name(&row.get::<_, String>(8)?, "event status")?,
        attempts: to_u32(row.get(9)?, "attempts")?,
        error: row.get(10)?,
    })
}

fn conversation_from_row(row: &Row<'_>) -> Result<Conversation, StoreError> {
    let key: String = row.get(0)?;
    let state: ConversationState = from_name(&row.get::<_, String>(4)?, "conversation state")?;
    let due_at: Option<String> = row.get(5)?;
    let session: Option<String> = row.get(6)?;
    let card: Option<String> = row.get(7)?;
    Ok(Conversation {
        key: key
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("{e}")))?,
        lane: from_name(&row.get::<_, String>(1)?, "lane")?,
        top_trust: from_name(&row.get::<_, String>(2)?, "trust")?,
        promoted: row.get(3)?,
        state,
        // A running conversation may hold the due time of events that arrived during its run.
        // That is internal; callers see a due time only while the conversation waits.
        due_at: match (state, due_at) {
            (ConversationState::Waiting, Some(text)) => Some(parse_ts(&text)?),
            _ => None,
        },
        session: session
            .as_deref()
            .map(|s| from_json(s, "session"))
            .transpose()?,
        card: card.as_deref().map(|s| from_json(s, "card")).transpose()?,
        last_event_at: parse_ts(&row.get::<_, String>(8)?)?,
        created_at: parse_ts(&row.get::<_, String>(9)?)?,
    })
}

fn audit_from_row(row: &Row<'_>) -> Result<AuditEntry, StoreError> {
    Ok(AuditEntry {
        at: parse_ts(&row.get::<_, String>(0)?)?,
        proposal_id: row.get(1)?,
        action: from_name(&row.get::<_, String>(2)?, "action")?,
        target: row.get(3)?,
        approver: from_json(&row.get::<_, String>(4)?, "approver")?,
        outcome: from_name(&row.get::<_, String>(5)?, "audit outcome")?,
        detail: row.get(6)?,
    })
}

fn load_conversation(conn: &Connection, key: &str) -> Result<Option<Conversation>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {CONVERSATION_COLS} FROM conversations WHERE key = ?1"
    ))?;
    let mut rows = stmt.query([key])?;
    match rows.next()? {
        Some(row) => Ok(Some(conversation_from_row(row)?)),
        None => Ok(None),
    }
}

fn load_events(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Event>, StoreError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(event_from_row(row)?);
    }
    Ok(out)
}

fn load_proposal(conn: &Connection, id: RowId) -> Result<Option<Proposal>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {PROPOSAL_COLS} FROM proposals WHERE id = ?1"
    ))?;
    let mut rows = stmt.query([id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let conversation: String = row.get(1)?;
    let run_id: String = row.get(2)?;
    let prepared: Option<String> = row.get(7)?;
    let mut proposal = Proposal {
        id: row.get(0)?,
        conversation: conversation
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("{e}")))?,
        run_id: run_id
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("bad run id {run_id:?}")))?,
        event_ids: Vec::new(),
        lane: from_name(&row.get::<_, String>(3)?, "lane")?,
        requested_by: from_json(&row.get::<_, String>(4)?, "requested_by")?,
        trust: from_name(&row.get::<_, String>(5)?, "trust")?,
        draft: from_json(&row.get::<_, String>(6)?, "draft")?,
        prepared: prepared
            .as_deref()
            .map(|p| from_json(p, "prepared change"))
            .transpose()?,
        decision: from_name(&row.get::<_, String>(8)?, "policy decision")?,
        reason: row.get(9)?,
        version: to_u32(row.get(10)?, "version")?,
        status: from_name(&row.get::<_, String>(11)?, "proposal status")?,
        result: row.get(12)?,
        created_at: parse_ts(&row.get::<_, String>(13)?)?,
        expires_at: parse_ts(&row.get::<_, String>(14)?)?,
    };
    drop(rows);
    let mut links = conn.prepare_cached(
        "SELECT event_id FROM proposal_events WHERE proposal_id = ?1 ORDER BY position",
    )?;
    proposal.event_ids = links
        .query_map([id], |r| r.get(0))?
        .collect::<Result<Vec<RowId>, _>>()?;
    Ok(Some(proposal))
}

fn load_proposals(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Proposal>, StoreError> {
    let ids = {
        let mut stmt = conn.prepare_cached(sql)?;
        stmt.query_map(params, |r| r.get::<_, RowId>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(p) = load_proposal(conn, id)? {
            out.push(p);
        }
    }
    Ok(out)
}

/// Puts a conversation into the state its events call for, after a run ended or was put back.
///
/// - Events still `Processing`: the conversation keeps `Running`.
/// - Events `New`: `Waiting`, due at the time stored when they arrived, or at the arrival of the
///   oldest of them when none was stored.
/// - Otherwise `Idle`.
///
/// `not_before` pushes the due time to at least that instant, for retries after a failure.
fn settle_conversation(
    conn: &Connection,
    key: &str,
    not_before: Option<Timestamp>,
) -> Result<(), StoreError> {
    let (processing, new): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(status = 'processing'), 0), COALESCE(SUM(status = 'new'), 0)
         FROM events WHERE conversation = ?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let floor = not_before.map(ts);
    if processing > 0 {
        conn.execute(
            "UPDATE conversations SET due_at = CASE WHEN ?2 IS NULL THEN due_at
               ELSE MAX(COALESCE(due_at, ?2), ?2) END
             WHERE key = ?1",
            params![key, floor],
        )?;
    } else if new > 0 {
        conn.execute(
            "UPDATE conversations SET state = 'waiting',
               due_at = COALESCE(due_at,
                 (SELECT MIN(received_at) FROM events WHERE conversation = ?1 AND status = 'new'))
             WHERE key = ?1",
            [key],
        )?;
        if let Some(floor) = floor {
            conn.execute(
                "UPDATE conversations SET due_at = MAX(due_at, ?2) WHERE key = ?1",
                params![key, floor],
            )?;
        }
    } else {
        conn.execute(
            "UPDATE conversations SET state = 'idle', due_at = NULL WHERE key = ?1",
            [key],
        )?;
    }
    end_promotions(conn, Some(key))
}

/// A promotion covers one unit of work. Once no promote event of a promoted conversation waits or
/// runs, the conversation goes back to the lane of its top trust (`Trust::lane`), and the owner
/// lane session of the promoted run is dropped, so later messages from other people start in the
/// research lane again. `key` limits this to one conversation; `None` checks all of them.
fn end_promotions(conn: &Connection, key: Option<&str>) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE conversations SET promoted = 0,
           lane = CASE top_trust WHEN 'owner' THEN 'owner' ELSE 'research' END,
           session = CASE top_trust WHEN 'owner' THEN session ELSE NULL END
         WHERE promoted = 1 AND (?1 IS NULL OR key = ?1)
           AND NOT EXISTS (SELECT 1 FROM events e
                           WHERE e.conversation = conversations.key AND e.kind = 'promote'
                             AND e.status IN ('new', 'processing'))",
        [key],
    )?;
    Ok(())
}

impl Store for SqliteStore {
    fn insert_event(
        &self,
        event: NewEvent,
        status: EventStatus,
        due_at: Timestamp,
    ) -> Result<Option<Event>, StoreError> {
        let tx = self.immediate()?;
        let stored = self.insert_event_in(&tx, event, status, due_at)?;
        tx.commit()?;
        Ok(stored)
    }

    fn has_event(&self, key: &EventKey) -> Result<bool, StoreError> {
        self.has_event_in(&self.conn, key)
    }

    fn count_events(&self, status: EventStatus) -> Result<u64, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE status = ?1",
            [name(&status)?],
            |r| r.get(0),
        )?;
        to_u64(n, "event count")
    }

    fn claim_next(&self, now: Timestamp) -> Result<Option<WorkItem>, StoreError> {
        let tx = self.immediate()?;
        let now = ts(now);
        loop {
            let key: Option<String> = tx
                .query_row(
                    "SELECT key FROM conversations
                     WHERE state = 'waiting' AND due_at IS NOT NULL AND due_at <= ?1
                     ORDER BY CASE lane WHEN 'owner' THEN 0 ELSE 1 END,
                              CASE top_trust WHEN 'owner' THEN 0 WHEN 'trusted' THEN 1 ELSE 2 END,
                              due_at, rowid
                     LIMIT 1",
                    [&now],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(key) = key else {
                tx.commit()?;
                return Ok(None);
            };
            let ids = {
                let mut stmt = tx.prepare_cached(
                    "UPDATE events SET status = 'processing'
                     WHERE conversation = ?1 AND status = 'new' RETURNING id",
                )?;
                stmt.query_map([&key], |r| r.get::<_, RowId>(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            if ids.is_empty() {
                // Waiting with nothing to do: repair and look at the next one.
                tx.execute(
                    "UPDATE conversations SET state = 'idle', due_at = NULL WHERE key = ?1",
                    [&key],
                )?;
                continue;
            }
            tx.execute(
                "UPDATE conversations SET state = 'running', due_at = NULL WHERE key = ?1",
                [&key],
            )?;
            let Some(conversation) = load_conversation(&tx, &key)? else {
                return Err(StoreError::Corrupt(format!("conversation {key} vanished")));
            };
            let events = load_events(
                &tx,
                &format!(
                    "SELECT {EVENT_COLS} FROM events
                     WHERE conversation = ?1 AND status = 'processing' ORDER BY id"
                ),
                [&key],
            )?;
            tx.commit()?;
            return Ok(Some(WorkItem {
                conversation,
                events,
            }));
        }
    }

    fn finish_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        status: EventStatus,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        let tx = self.immediate()?;
        let key = conversation.to_string();
        let status = name(&status)?;
        {
            // Only events of this conversation that this run holds are touched.
            let mut stmt = tx.prepare_cached(
                "UPDATE events SET status = ?1, error = ?2
                 WHERE id = ?3 AND conversation = ?4 AND status = 'processing'",
            )?;
            for id in event_ids {
                stmt.execute(params![status, error, id, key])?;
            }
        }
        settle_conversation(&tx, &key, None)?;
        tx.commit()?;
        Ok(())
    }

    fn retry_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        self.put_back(conversation, event_ids, retry_at, 1)
    }

    fn requeue_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        self.put_back(conversation, event_ids, retry_at, 0)
    }

    fn recover_interrupted(&self, now: Timestamp) -> Result<u64, StoreError> {
        let tx = self.immediate()?;
        // An event with proposals was past its run, so some of its actions may have gone out.
        // Running it again could repeat them, so it fails and the owner is told instead.
        tx.execute(
            "UPDATE events SET status = 'failed', error = ?1
             WHERE status = 'processing'
               AND EXISTS (SELECT 1 FROM proposal_events pe WHERE pe.event_id = events.id)",
            [INTERRUPTED],
        )?;
        // What is still processing was interrupted inside its run, before any action.
        tx.execute(
            "UPDATE events SET status = 'new' WHERE status = 'processing'",
            [],
        )?;
        let recovered = tx.execute(
            "UPDATE conversations SET state = 'waiting', due_at = ?1
             WHERE state = 'running'
               AND EXISTS (SELECT 1 FROM events e
                           WHERE e.conversation = conversations.key AND e.status = 'new')",
            [ts(now)],
        )?;
        tx.execute(
            "UPDATE conversations SET state = 'idle', due_at = NULL WHERE state = 'running'",
            [],
        )?;
        // A promoted run that failed here is over: its promotion ends with it.
        end_promotions(&tx, None)?;
        tx.commit()?;
        Ok(recovered as u64)
    }

    fn interrupted_with_proposals(&self) -> Result<Vec<ConversationKey>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT e.conversation FROM events e
             WHERE e.status = 'processing'
               AND EXISTS (SELECT 1 FROM proposal_events pe WHERE pe.event_id = e.id)
             ORDER BY e.conversation",
        )?;
        let keys = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        keys.into_iter()
            .map(|key| {
                key.parse().map_err(|err: crate::model::ParseKeyError| {
                    StoreError::Corrupt(err.to_string())
                })
            })
            .collect()
    }

    fn recent_events(
        &self,
        conversation: &ConversationKey,
        limit_to: usize,
    ) -> Result<Vec<Event>, StoreError> {
        let mut events = load_events(
            &self.conn,
            &format!(
                "SELECT {EVENT_COLS} FROM events WHERE conversation = ?1 ORDER BY id DESC LIMIT ?2"
            ),
            params![conversation.to_string(), limit(limit_to)],
        )?;
        events.reverse();
        Ok(events)
    }

    fn conversation(&self, key: &ConversationKey) -> Result<Option<Conversation>, StoreError> {
        load_conversation(&self.conn, &key.to_string())
    }

    fn latest_owner_dm(&self, channel: &str) -> Result<Option<Conversation>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {CONVERSATION_COLS} FROM conversations WHERE dm_channel = ?1
             ORDER BY last_event_at DESC, rowid DESC LIMIT 1"
        ))?;
        let mut rows = stmt.query([channel])?;
        match rows.next()? {
            Some(row) => Ok(Some(conversation_from_row(row)?)),
            None => Ok(None),
        }
    }

    fn set_session(
        &self,
        key: &ConversationKey,
        session: Option<&SessionRef>,
    ) -> Result<(), StoreError> {
        match session {
            None => {
                self.conn.execute(
                    "UPDATE conversations SET session = NULL WHERE key = ?1",
                    [key.to_string()],
                )?;
            }
            Some(session) => {
                // Stored only when the lanes match. A run that finishes after its conversation
                // was promoted must not hand its research session to the owner lane.
                self.conn.execute(
                    "UPDATE conversations SET session = ?2 WHERE key = ?1 AND lane = ?3",
                    params![
                        key.to_string(),
                        serde_json::to_string(session)?,
                        name(&session.lane)?
                    ],
                )?;
            }
        }
        Ok(())
    }

    fn promote(&self, event: NewEvent, due_at: Timestamp) -> Result<Option<Event>, StoreError> {
        if !matches!(event.payload, EventPayload::Promote(_)) {
            return Ok(None);
        }
        let tx = self.immediate()?;
        let key = event.conversation.to_string();
        let research = matches!(
            load_conversation(&tx, &key)?,
            Some(c) if c.lane == Lane::Research
        );
        if !research || self.has_event_in(&tx, &event.key)? {
            return Ok(None);
        }
        tx.execute(
            "UPDATE conversations SET lane = 'owner', promoted = 1, session = NULL WHERE key = ?1",
            [&key],
        )?;
        let stored = self.insert_event_in(&tx, event, EventStatus::New, due_at)?;
        tx.commit()?;
        Ok(stored)
    }

    fn least_trusted_author(
        &self,
        conversation: &ConversationKey,
    ) -> Result<Option<Event>, StoreError> {
        let mut events = load_events(
            &self.conn,
            &format!(
                "SELECT {EVENT_COLS} FROM events WHERE conversation = ?1 AND kind != 'promote'
                 ORDER BY CASE trust WHEN 'other' THEN 0 WHEN 'trusted' THEN 1 ELSE 2 END, id DESC
                 LIMIT 1"
            ),
            [conversation.to_string()],
        )?;
        Ok(events.pop())
    }

    fn set_card(&self, key: &ConversationKey, card: &MessageRef) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE conversations SET card = ?2 WHERE key = ?1",
            params![key.to_string(), serde_json::to_string(card)?],
        )?;
        Ok(())
    }

    fn insert_proposal(&self, proposal: NewProposal) -> Result<Proposal, StoreError> {
        let status = match proposal.decision {
            PolicyDecision::Auto => ProposalStatus::Approved,
            PolicyDecision::Ask => ProposalStatus::Pending,
            PolicyDecision::Refuse => ProposalStatus::Refused,
        };
        let key = proposal.conversation.to_string();
        let run_id = proposal.run_id.to_string();
        let tx = self.immediate()?;
        if status == ProposalStatus::Pending {
            // One card per conversation: the newest run's questions replace older ones.
            supersede_others(&tx, &key, &run_id)?;
        }
        let prepared = proposal
            .prepared
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let id: RowId = tx.query_row(
            "INSERT INTO proposals
               (conversation, run_id, lane, requested_by, trust, action, draft, prepared, decision,
                reason, version, status, result, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13, ?14)
             RETURNING id",
            params![
                key,
                run_id,
                name(&proposal.lane)?,
                serde_json::to_string(&proposal.requested_by)?,
                name(&proposal.trust)?,
                name(&proposal.draft.action)?,
                serde_json::to_string(&proposal.draft)?,
                prepared,
                name(&proposal.decision)?,
                proposal.reason,
                proposal.version,
                name(&status)?,
                ts(Utc::now()),
                ts(proposal.expires_at),
            ],
            |r| r.get(0),
        )?;
        {
            let mut link = tx.prepare_cached(
                "INSERT OR IGNORE INTO proposal_events (proposal_id, event_id, position)
                 VALUES (?1, ?2, ?3)",
            )?;
            for (position, event_id) in proposal.event_ids.iter().enumerate() {
                link.execute(params![id, event_id, limit(position)])?;
            }
        }
        let Some(stored) = load_proposal(&tx, id)? else {
            return Err(StoreError::Corrupt(format!("proposal {id} vanished")));
        };
        tx.commit()?;
        Ok(stored)
    }

    fn supersede_pending(
        &self,
        key: &ConversationKey,
        run_id: uuid::Uuid,
    ) -> Result<u64, StoreError> {
        let changed = supersede_others(&self.conn, &key.to_string(), &run_id.to_string())?;
        Ok(changed as u64)
    }

    fn proposal(&self, id: RowId) -> Result<Option<Proposal>, StoreError> {
        load_proposal(&self.conn, id)
    }

    fn transition_proposal(
        &self,
        id: RowId,
        from: ProposalStatus,
        to: ProposalStatus,
        result: Option<&str>,
    ) -> Result<bool, StoreError> {
        // The status check lives in the WHERE clause, so only one of two racing callers wins.
        let changed = self.conn.execute(
            "UPDATE proposals SET status = ?1, result = COALESCE(?2, result)
             WHERE id = ?3 AND status = ?4",
            params![name(&to)?, result, id, name(&from)?],
        )?;
        Ok(changed == 1)
    }

    fn set_proposal_text(&self, id: RowId, text: &str) -> Result<bool, StoreError> {
        // Only text actions have text to replace; a push has none, and gets none.
        let changed = self.conn.execute(
            "UPDATE proposals SET draft = json_set(draft, '$.text', ?2)
             WHERE id = ?1 AND status = 'pending' AND json_type(draft, '$.text') = 'text'",
            params![id, text],
        )?;
        Ok(changed == 1)
    }

    fn proposals_with_status(&self, status: ProposalStatus) -> Result<Vec<Proposal>, StoreError> {
        load_proposals(
            &self.conn,
            "SELECT id FROM proposals WHERE status = ?1 ORDER BY id",
            [name(&status)?],
        )
    }

    fn pending_for(&self, key: &ConversationKey) -> Result<Vec<Proposal>, StoreError> {
        load_proposals(
            &self.conn,
            "SELECT id FROM proposals WHERE conversation = ?1 AND status = 'pending' ORDER BY id",
            [key.to_string()],
        )
    }

    fn expire_proposals(&self, now: Timestamp) -> Result<Vec<Proposal>, StoreError> {
        let tx = self.immediate()?;
        let expired = load_proposals(
            &tx,
            "UPDATE proposals SET status = 'expired'
             WHERE status = 'pending' AND expires_at < ?1 RETURNING id",
            [ts(now)],
        )?;
        tx.commit()?;
        let mut expired = expired;
        expired.sort_by_key(|p| p.id);
        Ok(expired)
    }

    fn cursor(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM cursors WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    fn set_cursor(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO cursors (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    fn cached(&self, key: &str, version: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM cache WHERE key = ?1 AND version = ?2",
                [key, version],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn put_cached(&self, key: &str, version: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO cache (key, version, value, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (key) DO UPDATE SET version = excluded.version, value = excluded.value,
               updated_at = excluded.updated_at",
            params![key, version, value, ts(Utc::now())],
        )?;
        Ok(())
    }

    fn record_run(&self, run: &RunRecord) -> Result<(), StoreError> {
        // Keyed by run id, so recording the same run twice never counts it twice.
        self.conn.execute(
            "INSERT INTO runs
               (run_id, conversation, lane, model, session_id, started_at, finished_at, cost_usd,
                ok, error, bridge_calls)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (run_id) DO UPDATE SET
               conversation = excluded.conversation, lane = excluded.lane,
               model = excluded.model, session_id = excluded.session_id,
               started_at = excluded.started_at, finished_at = excluded.finished_at,
               cost_usd = excluded.cost_usd, ok = excluded.ok, error = excluded.error,
               bridge_calls = excluded.bridge_calls",
            params![
                run.run_id.to_string(),
                run.conversation.to_string(),
                name(&run.lane)?,
                run.model,
                run.session_id,
                ts(run.started_at),
                ts(run.finished_at),
                sane_cost(run.cost_usd),
                run.ok,
                run.error,
                run.bridge_calls,
            ],
        )?;
        Ok(())
    }

    fn usage_since(&self, since: Timestamp) -> Result<Usage, StoreError> {
        let (runs, cost_usd): (i64, f64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(cost_usd), 0.0) FROM runs WHERE finished_at >= ?1",
            [ts(since)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Usage {
            runs: to_u32(runs, "run count")?,
            cost_usd,
        })
    }

    fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO audit (at, proposal_id, action, target, approver, outcome, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                ts(entry.at),
                entry.proposal_id,
                name(&entry.action)?,
                entry.target,
                serde_json::to_string(&entry.approver)?,
                name(&entry.outcome)?,
                entry.detail,
            ],
        )?;
        Ok(())
    }

    fn recent_audit(&self, limit_to: usize) -> Result<Vec<AuditEntry>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {AUDIT_COLS} FROM audit ORDER BY id DESC LIMIT ?1"
        ))?;
        let mut rows = stmt.query([limit(limit_to)])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(audit_from_row(row)?);
        }
        Ok(out)
    }

    fn prune_before(&self, cutoff: Timestamp) -> Result<u64, StoreError> {
        let cutoff = ts(cutoff);
        let tx = self.immediate()?;
        let keys: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT key FROM conversations c
                 WHERE c.state = 'idle' AND c.created_at < ?1
                   AND NOT EXISTS (SELECT 1 FROM events e
                                   WHERE e.conversation = c.key AND e.received_at >= ?1)
                   AND NOT EXISTS (SELECT 1 FROM events e
                                   WHERE e.conversation = c.key
                                     AND e.status IN ('new', 'processing'))
                   AND NOT EXISTS (SELECT 1 FROM proposals p
                                   WHERE p.conversation = c.key
                                     AND p.status IN ('pending', 'approved'))",
            )?;
            stmt.query_map([&cutoff], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        // Children first, because foreign keys are on.
        for key in &keys {
            tx.execute(
                "INSERT OR IGNORE INTO pruned_event_keys (key)
                 SELECT key FROM events WHERE conversation = ?1",
                [key],
            )?;
            tx.execute(
                "DELETE FROM proposal_events WHERE proposal_id IN
                   (SELECT id FROM proposals WHERE conversation = ?1)
                 OR event_id IN (SELECT id FROM events WHERE conversation = ?1)",
                [key],
            )?;
            tx.execute("DELETE FROM proposals WHERE conversation = ?1", [key])?;
            tx.execute("DELETE FROM events WHERE conversation = ?1", [key])?;
            tx.execute("DELETE FROM conversations WHERE key = ?1", [key])?;
        }
        tx.execute("DELETE FROM runs WHERE finished_at < ?1", [&cutoff])?;
        tx.execute("DELETE FROM cache WHERE updated_at < ?1", [&cutoff])?;
        tx.commit()?;
        Ok(keys.len() as u64)
    }
}

impl SqliteStore {
    /// `Store::insert_event` inside the caller's transaction.
    fn insert_event_in(
        &self,
        tx: &Transaction<'_>,
        event: NewEvent,
        status: EventStatus,
        due_at: Timestamp,
    ) -> Result<Option<Event>, StoreError> {
        // Checked first, so a duplicate leaves its conversation untouched.
        if self.has_event_in(tx, &event.key)? {
            return Ok(None);
        }
        let key = event.conversation.to_string();
        let occurred = ts(event.occurred_at);
        tx.execute(
            "INSERT INTO conversations
               (key, dm_channel, lane, top_trust, promoted, state, due_at, session, card,
                last_event_at, created_at)
             VALUES (?1, ?2, ?3, ?4, 0, 'idle', NULL, NULL, NULL, ?5, ?6)
             ON CONFLICT (key) DO UPDATE SET last_event_at = MAX(last_event_at, excluded.last_event_at)",
            params![
                key,
                dm_channel(&event.conversation),
                name(&event.trust.lane())?,
                name(&event.trust)?,
                occurred,
                ts(event.received_at),
            ],
        )?;

        let id: RowId = tx.query_row(
            "INSERT INTO events
               (key, kind, conversation, trust, sender, payload, occurred_at, received_at, status,
                attempts, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL)
             RETURNING id",
            params![
                event.key.0,
                name(&event.payload.kind())?,
                key,
                name(&event.trust)?,
                serde_json::to_string(&event.sender)?,
                serde_json::to_string(&event.payload)?,
                occurred,
                ts(event.received_at),
                name(&status)?,
            ],
            |r| r.get(0),
        )?;

        // Only new work raises the conversation's trust and schedules it. A skipped event is
        // remembered so it is never handled, and must not change how other work is ordered.
        if status == EventStatus::New {
            let Some(current) = load_conversation(tx, &key)? else {
                return Err(StoreError::Corrupt(format!("conversation {key} vanished")));
            };
            // The owner's "do it" is not content of the conversation, so it never raises its trust.
            let top_trust = match event.payload {
                EventPayload::Promote(_) => current.top_trust,
                _ => current.top_trust.min(event.trust),
            };
            let lane = lane_for(top_trust, current.promoted);
            // A session never changes lanes. When the lane changes, the next run starts fresh.
            let keep_session = current.session.as_ref().is_some_and(|s| s.lane == lane);
            tx.execute(
                "UPDATE conversations SET top_trust = ?2, lane = ?3,
                   session = CASE WHEN ?4 THEN session ELSE NULL END,
                   state = CASE WHEN state = 'running' THEN 'running' ELSE 'waiting' END,
                   due_at = ?5
                 WHERE key = ?1",
                params![
                    key,
                    name(&top_trust)?,
                    name(&lane)?,
                    keep_session,
                    ts(due_at)
                ],
            )?;
        }
        Ok(Some(Event::from_new(id, event, status)))
    }

    fn has_event_in(&self, conn: &Connection, key: &EventKey) -> Result<bool, StoreError> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM events WHERE key = ?1
                 UNION ALL SELECT 1 FROM pruned_event_keys WHERE key = ?1",
                [&key.0],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Duration as Span;
    use uuid::Uuid;

    use super::*;

    fn t0() -> Timestamp {
        DateTime::parse_from_rfc3339("2026-03-01T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn at(seconds: i64) -> Timestamp {
        t0() + Span::seconds(seconds)
    }

    fn mem() -> SqliteStore {
        SqliteStore::open_in_memory().unwrap()
    }

    fn actor(id: &str) -> Actor {
        Actor {
            id: id.into(),
            name: format!("name of {id}"),
            is_bot: false,
        }
    }

    fn thread(ts: &str) -> ConversationKey {
        ConversationKey::SlackThread {
            channel: "C1".into(),
            thread_ts: ts.into(),
        }
    }

    fn dm(channel: &str, opened: &str) -> ConversationKey {
        ConversationKey::OwnerDm {
            channel: channel.into(),
            opened_ts: opened.into(),
        }
    }

    fn mr() -> ConversationKey {
        ConversationKey::MergeRequest {
            project: "group/repo".into(),
            iid: 12,
        }
    }

    /// An event with a payload that matches its trust: an owner DM for the owner, a Slack mention
    /// for everyone else. The store does not look inside the payload.
    fn event(key: &str, conversation: ConversationKey, trust: Trust, seconds: i64) -> NewEvent {
        let payload = match trust {
            Trust::Owner => EventPayload::OwnerDm(OwnerDm {
                channel: "D1".into(),
                ts: format!("{seconds}.000100"),
                text: "look at this".into(),
                command: None,
            }),
            _ => EventPayload::SlackMention(SlackMention {
                message: SlackMessage {
                    channel: "C1".into(),
                    ts: format!("{seconds}.000100"),
                    thread_ts: None,
                    user: Some("U2".into()),
                    bot_id: None,
                    team: Some("T1".into()),
                    subtype: None,
                    channel_type: Some("channel".into()),
                    text: "<@U1> can you check?".into(),
                    permalink: None,
                },
                channel_name: "#team".into(),
                author: actor("U2"),
                target: MentionTarget::Owner,
                delivery: SlackDelivery::UserEvent,
            }),
        };
        NewEvent {
            key: EventKey(key.into()),
            conversation,
            trust,
            sender: actor(if trust == Trust::Owner { "U1" } else { "U2" }),
            payload,
            occurred_at: at(seconds),
            received_at: at(seconds + 1),
        }
    }

    fn add(store: &SqliteStore, e: NewEvent, due: i64) -> Event {
        store
            .insert_event(e, EventStatus::New, at(due))
            .unwrap()
            .expect("new key")
    }

    /// The owner's "do it" for `conversation`, as the daemon builds it.
    fn promote_event(key: &str, conversation: ConversationKey, seconds: i64) -> NewEvent {
        NewEvent {
            payload: EventPayload::Promote(OwnerDm {
                channel: "D1".into(),
                ts: format!("{seconds}.000200"),
                text: "do it".into(),
                command: None,
            }),
            ..event(key, conversation, Trust::Owner, seconds)
        }
    }

    fn skip(store: &SqliteStore, e: NewEvent, due: i64) -> Event {
        store
            .insert_event(e, EventStatus::Skipped, at(due))
            .unwrap()
            .expect("new key")
    }

    fn draft(action: ActionKind, text: Option<&str>) -> ProposalDraft {
        ProposalDraft {
            action,
            target: ActionTarget::Slack {
                channel: "C1".into(),
                thread_ts: Some("1.0".into()),
            },
            text: text.map(str::to_owned),
            change: None,
            confidence: 0.8,
            questions: vec!["Which branch?".into()],
            evidence: vec![Evidence {
                claim: "It failed on main.".into(),
                url: Some("https://example.test/job/1".into()),
                call_id: Some(3),
            }],
            ask_owner: false,
        }
    }

    fn proposal(
        conversation: ConversationKey,
        run_id: Uuid,
        event_ids: Vec<RowId>,
        decision: PolicyDecision,
    ) -> NewProposal {
        NewProposal {
            conversation,
            run_id,
            event_ids,
            lane: Lane::Research,
            requested_by: actor("U2"),
            trust: Trust::Other,
            draft: draft(ActionKind::SlackReply, Some("On it.")),
            prepared: None,
            decision,
            reason: "replies as the owner need a tap".into(),
            version: 1,
            expires_at: at(86_400),
        }
    }

    fn session(lane: Lane) -> SessionRef {
        SessionRef {
            harness: HarnessKind::Claude,
            id: "sess-1".into(),
            lane,
            cwd: PathBuf::from("/tmp/run"),
            started_at: at(0),
            last_used_at: at(60),
            cost_usd: 0.42,
            runs: 2,
            owner_only: false,
        }
    }

    fn run(cost: f64, finished: i64) -> RunRecord {
        RunRecord {
            run_id: Uuid::new_v4(),
            conversation: thread("1.0"),
            lane: Lane::Research,
            model: "claude-opus-5-5".into(),
            session_id: Some("sess-1".into()),
            started_at: at(finished - 30),
            finished_at: at(finished),
            cost_usd: cost,
            ok: true,
            error: None,
            bridge_calls: 4,
        }
    }

    fn audit(detail: &str, seconds: i64) -> AuditEntry {
        AuditEntry {
            at: at(seconds),
            proposal_id: Some(7),
            action: ActionKind::GitlabNote,
            target: "MR group/repo!12".into(),
            approver: Approver::OwnerTap {
                user_id: "U1".into(),
            },
            outcome: AuditOutcome::Executed,
            detail: detail.into(),
        }
    }

    fn conv(store: &SqliteStore, key: &ConversationKey) -> Conversation {
        store.conversation(key).unwrap().expect("conversation")
    }

    fn ids(events: &[Event]) -> Vec<RowId> {
        events.iter().map(|e| e.id).collect()
    }

    fn proposal_ids(proposals: Vec<Proposal>) -> Vec<RowId> {
        proposals.into_iter().map(|p| p.id).collect()
    }

    // -----------------------------------------------------------------------------------------
    // Opening and migrations
    // -----------------------------------------------------------------------------------------

    #[test]
    fn schema_version_matches_the_migrations() {
        assert_eq!(SCHEMA_VERSION as usize, MIGRATIONS.len());
        let store = mem();
        assert_eq!(schema_version(&store.conn).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn open_creates_parents_a_private_file_and_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("nested").join("standin.db");
        let store = SqliteStore::open(&path).unwrap();
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = store
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[cfg(unix)]
    #[test]
    fn open_tightens_an_existing_loose_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("standin.db");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        SqliteStore::open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn reopening_keeps_data_and_does_not_migrate_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("standin.db");
        {
            let store = SqliteStore::open(&path).unwrap();
            store.set_cursor("gitlab.todos", "42").unwrap();
            add(&store, event("e1", thread("1.0"), Trust::Other, 0), 90);
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.cursor("gitlab.todos").unwrap().as_deref(), Some("42"));
        assert!(store.has_event(&EventKey("e1".into())).unwrap());
        assert_eq!(schema_version(&store.conn).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("standin.db");
        drop(SqliteStore::open(&path).unwrap());
        let raw = Connection::open(&path).unwrap();
        raw.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(raw);
        let err = SqliteStore::open(&path).err().expect("refused");
        assert!(
            matches!(err, StoreError::Corrupt(ref m) if m.contains("newer")),
            "{err}"
        );
    }

    #[test]
    fn a_v1_database_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("standin.db");
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, dedupe_key TEXT NOT NULL,
               kind TEXT NOT NULL, payload TEXT NOT NULL, status TEXT NOT NULL,
               attempts INTEGER NOT NULL DEFAULT 0, error TEXT, created_at TEXT NOT NULL);
             INSERT INTO events (dedupe_key, kind, payload, status, created_at)
               VALUES ('todo:1', 'gitlab_mention', '{}', 'new', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        drop(raw);

        let err = SqliteStore::open(&path).err().expect("refused");
        assert!(
            matches!(err, StoreError::Corrupt(ref m) if m.contains("v1")),
            "{err}"
        );

        let raw = Connection::open(&path).unwrap();
        let tables: Vec<String> = raw
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(tables, vec!["events".to_owned()]);
        assert_eq!(schema_version(&raw).unwrap(), 0);
    }

    #[test]
    fn sql_literals_match_the_serde_names() {
        assert_eq!(name(&EventStatus::New).unwrap(), "new");
        assert_eq!(name(&EventStatus::Processing).unwrap(), "processing");
        assert_eq!(name(&ConversationState::Idle).unwrap(), "idle");
        assert_eq!(name(&ConversationState::Waiting).unwrap(), "waiting");
        assert_eq!(name(&ConversationState::Running).unwrap(), "running");
        assert_eq!(name(&Lane::Owner).unwrap(), "owner");
        assert_eq!(name(&Lane::Research).unwrap(), "research");
        assert_eq!(name(&Trust::Owner).unwrap(), "owner");
        assert_eq!(name(&Trust::Trusted).unwrap(), "trusted");
        assert_eq!(name(&ProposalStatus::Pending).unwrap(), "pending");
        assert_eq!(name(&ProposalStatus::Approved).unwrap(), "approved");
        assert_eq!(name(&ProposalStatus::Superseded).unwrap(), "superseded");
        assert_eq!(name(&ProposalStatus::Expired).unwrap(), "expired");
        assert!(from_name::<EventStatus>("bogus", "event status").is_err());
    }

    #[test]
    fn stored_times_round_trip_and_sort_as_text() {
        let precise = t0() + Span::nanoseconds(123_456_789);
        assert_eq!(parse_ts(&ts(precise)).unwrap(), precise);
        assert!(ts(at(9)) < ts(at(10)));
        assert!(ts(t0()) < ts(t0() + Span::nanoseconds(1)));
        assert!(parse_ts("yesterday").is_err());
    }

    // -----------------------------------------------------------------------------------------
    // Events and conversations
    // -----------------------------------------------------------------------------------------

    #[test]
    fn insert_event_returns_the_stored_event_and_none_for_a_duplicate() {
        let store = mem();
        let new = event("slack:C1:1.0", thread("1.0"), Trust::Other, 0);
        let stored = add(&store, new.clone(), 90);
        assert_eq!(
            stored,
            Event::from_new(stored.id, new.clone(), EventStatus::New)
        );
        assert_eq!(
            store.recent_events(&thread("1.0"), 1).unwrap(),
            vec![stored.clone()]
        );

        // A duplicate is ignored in any status, and leaves the conversation untouched.
        let before = store.conversation(&thread("1.0")).unwrap();
        assert!(
            store
                .insert_event(new.clone(), EventStatus::Skipped, at(500))
                .unwrap()
                .is_none()
        );
        assert_eq!(store.conversation(&thread("1.0")).unwrap(), before);

        store.claim_next(at(90)).unwrap().unwrap();
        store
            .finish_work(&thread("1.0"), &[stored.id], EventStatus::Done, None)
            .unwrap();
        assert!(
            store
                .insert_event(new, EventStatus::New, at(0))
                .unwrap()
                .is_none()
        );
        assert_eq!(store.count_events(EventStatus::Done).unwrap(), 1);
        assert_eq!(conv(&store, &thread("1.0")).state, ConversationState::Idle);
    }

    #[test]
    fn has_event_and_count_events_see_every_status() {
        let store = mem();
        assert!(!store.has_event(&EventKey("a".into())).unwrap());
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        add(&store, event("b", thread("2.0"), Trust::Other, 0), 0);
        skip(&store, event("c", thread("3.0"), Trust::Other, 0), 0);
        assert!(store.has_event(&EventKey("c".into())).unwrap());
        assert!(!store.has_event(&EventKey("d".into())).unwrap());
        store.claim_next(at(0)).unwrap().unwrap();
        let counts: Vec<u64> = [
            EventStatus::New,
            EventStatus::Processing,
            EventStatus::Done,
            EventStatus::Failed,
            EventStatus::Skipped,
        ]
        .into_iter()
        .map(|s| store.count_events(s).unwrap())
        .collect();
        assert_eq!(counts, vec![1, 1, 0, 0, 1]);
    }

    #[test]
    fn a_new_event_creates_a_waiting_conversation() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 90);
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.key, thread("1.0"));
        assert_eq!(c.lane, Lane::Research);
        assert_eq!(c.top_trust, Trust::Other);
        assert!(!c.promoted);
        assert_eq!(c.state, ConversationState::Waiting);
        assert_eq!(c.due_at, Some(at(90)));
        assert_eq!(c.session, None);
        assert_eq!(c.card, None);
        assert_eq!(c.last_event_at, at(0));
        assert_eq!(c.created_at, at(1));
        assert_eq!(store.conversation(&thread("9.9")).unwrap(), None);
    }

    #[test]
    fn a_skipped_event_creates_an_idle_conversation_and_schedules_nothing() {
        let store = mem();
        skip(&store, event("a", thread("1.0"), Trust::Trusted, 0), 90);
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.state, ConversationState::Idle);
        assert_eq!(c.due_at, None);
        assert_eq!(c.top_trust, Trust::Trusted);

        add(&store, event("b", thread("2.0"), Trust::Other, 10), 100);
        skip(&store, event("c", thread("2.0"), Trust::Trusted, 20), 5);
        let c = conv(&store, &thread("2.0"));
        // The skipped event moved the last activity, but neither the schedule nor the trust.
        assert_eq!(c.state, ConversationState::Waiting);
        assert_eq!(c.due_at, Some(at(100)));
        assert_eq!(c.top_trust, Trust::Other);
        assert_eq!(c.last_event_at, at(20));
        assert!(store.claim_next(at(99)).unwrap().is_none());
        let item = store.claim_next(at(100)).unwrap().unwrap();
        assert_eq!(item.events.len(), 1, "skipped events are never claimed");
    }

    #[test]
    fn new_events_raise_trust_move_the_due_time_and_keep_last_activity_monotonic() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 50), 140);
        add(&store, event("b", thread("1.0"), Trust::Trusted, 60), 150);
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.top_trust, Trust::Trusted);
        assert_eq!(c.lane, Lane::Research);
        assert_eq!(c.due_at, Some(at(150)));
        assert_eq!(c.last_event_at, at(60));

        // An older message found later by the sweep never moves last activity backwards, and a
        // lower tier never lowers the top trust.
        add(&store, event("c", thread("1.0"), Trust::Other, 10), 160);
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.last_event_at, at(60));
        assert_eq!(c.top_trust, Trust::Trusted);
        assert_eq!(c.due_at, Some(at(160)));
    }

    #[test]
    fn claim_waits_for_the_due_time() {
        let store = mem();
        assert!(store.claim_next(at(0)).unwrap().is_none());
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 90);
        assert!(store.claim_next(at(89)).unwrap().is_none());
        assert_eq!(
            conv(&store, &thread("1.0")).state,
            ConversationState::Waiting
        );
        let item = store.claim_next(at(90)).unwrap().unwrap();
        assert_eq!(item.conversation.key, thread("1.0"));
    }

    #[test]
    fn claim_order_is_owner_lane_then_trust_then_due_time() {
        let store = mem();
        add(
            &store,
            event("other-early", thread("1.0"), Trust::Other, 0),
            10,
        );
        add(
            &store,
            event("trusted-late", thread("2.0"), Trust::Trusted, 0),
            30,
        );
        add(
            &store,
            event("trusted-early", thread("3.0"), Trust::Trusted, 0),
            20,
        );
        add(&store, event("owner", dm("D1", "4.0"), Trust::Owner, 0), 40);
        // A promoted research conversation runs in the owner lane, ahead of trusted work.
        add(
            &store,
            event("promoted", thread("5.0"), Trust::Other, 0),
            50,
        );
        store
            .promote(promote_event("do-it", thread("5.0"), 50), at(50))
            .unwrap()
            .expect("promoted");

        let order: Vec<ConversationKey> = std::iter::from_fn(|| store.claim_next(at(100)).unwrap())
            .map(|item| item.conversation.key)
            .collect();
        assert_eq!(
            order,
            vec![
                dm("D1", "4.0"),
                thread("5.0"),
                thread("3.0"),
                thread("2.0"),
                thread("1.0")
            ]
        );
    }

    #[test]
    fn claim_marks_running_and_processing_and_returns_events_oldest_first() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 90);
        let b = add(&store, event("b", thread("1.0"), Trust::Other, 5), 95);
        let item = store.claim_next(at(100)).unwrap().unwrap();
        assert_eq!(item.conversation.state, ConversationState::Running);
        assert_eq!(item.conversation.due_at, None);
        assert_eq!(ids(&item.events), vec![a.id, b.id]);
        assert!(
            item.events
                .iter()
                .all(|e| e.status == EventStatus::Processing)
        );
        assert_eq!(item.events[1].payload, b.payload);
        // A running conversation is never handed out again.
        assert!(store.claim_next(at(1_000)).unwrap().is_none());
    }

    #[test]
    fn events_arriving_during_a_run_wait_for_the_next_run() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let item = store.claim_next(at(0)).unwrap().unwrap();
        assert_eq!(ids(&item.events), vec![a.id]);
        let b = add(&store, event("b", thread("1.0"), Trust::Other, 10), 100);
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.state, ConversationState::Running);
        assert_eq!(c.due_at, None, "the due time is only shown while waiting");
        assert!(store.claim_next(at(500)).unwrap().is_none());

        store
            .finish_work(&thread("1.0"), &[a.id], EventStatus::Done, None)
            .unwrap();
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.state, ConversationState::Waiting);
        assert_eq!(c.due_at, Some(at(100)));
        assert!(store.claim_next(at(99)).unwrap().is_none());
        let next = store.claim_next(at(100)).unwrap().unwrap();
        assert_eq!(ids(&next.events), vec![b.id]);
    }

    #[test]
    fn finish_work_records_status_and_error_and_goes_idle() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let b = add(&store, event("b", thread("1.0"), Trust::Other, 1), 0);
        store.claim_next(at(0)).unwrap().unwrap();
        store
            .finish_work(
                &thread("1.0"),
                &[a.id, b.id],
                EventStatus::Failed,
                Some("boom"),
            )
            .unwrap();
        let events = store.recent_events(&thread("1.0"), 10).unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|e| e.status == EventStatus::Failed && e.error.as_deref() == Some("boom"))
        );
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.state, ConversationState::Idle);
        assert_eq!(c.due_at, None);
    }

    #[test]
    fn finish_work_only_touches_events_this_run_holds() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let other = add(&store, event("x", thread("2.0"), Trust::Other, 0), 500);
        store.claim_next(at(0)).unwrap().unwrap();
        // The id of another conversation's event is ignored.
        store
            .finish_work(&thread("1.0"), &[a.id, other.id], EventStatus::Done, None)
            .unwrap();
        // A second finish of an event that is no longer processing is ignored.
        store
            .finish_work(&thread("1.0"), &[a.id], EventStatus::Failed, Some("late"))
            .unwrap();
        let a_now = &store.recent_events(&thread("1.0"), 1).unwrap()[0];
        assert_eq!(
            (a_now.status, a_now.error.as_deref()),
            (EventStatus::Done, None)
        );
        let x_now = &store.recent_events(&thread("2.0"), 1).unwrap()[0];
        assert_eq!(x_now.status, EventStatus::New);
        assert_eq!(
            conv(&store, &thread("2.0")).state,
            ConversationState::Waiting
        );
    }

    #[test]
    fn finishing_part_of_a_run_keeps_the_conversation_running() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let b = add(&store, event("b", thread("1.0"), Trust::Other, 1), 0);
        store.claim_next(at(0)).unwrap().unwrap();
        store
            .finish_work(&thread("1.0"), &[a.id], EventStatus::Done, None)
            .unwrap();
        assert_eq!(
            conv(&store, &thread("1.0")).state,
            ConversationState::Running
        );
        store
            .finish_work(&thread("1.0"), &[b.id], EventStatus::Done, None)
            .unwrap();
        assert_eq!(conv(&store, &thread("1.0")).state, ConversationState::Idle);
    }

    #[test]
    fn retry_work_counts_the_attempt_and_waits_until_retry_at() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        store.claim_next(at(0)).unwrap().unwrap();
        store.retry_work(&thread("1.0"), &[a.id], at(300)).unwrap();
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.state, ConversationState::Waiting);
        assert_eq!(c.due_at, Some(at(300)));
        assert!(store.claim_next(at(299)).unwrap().is_none());
        let item = store.claim_next(at(300)).unwrap().unwrap();
        assert_eq!(item.events[0].attempts, 1);
        assert_eq!(item.events[0].status, EventStatus::Processing);

        store.retry_work(&thread("1.0"), &[a.id], at(400)).unwrap();
        let item = store.claim_next(at(400)).unwrap().unwrap();
        assert_eq!(item.events[0].attempts, 2);

        // A finished event is not brought back.
        store
            .finish_work(
                &thread("1.0"),
                &[a.id],
                EventStatus::Failed,
                Some("gave up"),
            )
            .unwrap();
        store.retry_work(&thread("1.0"), &[a.id], at(500)).unwrap();
        assert_eq!(store.count_events(EventStatus::New).unwrap(), 0);
        assert_eq!(conv(&store, &thread("1.0")).state, ConversationState::Idle);
    }

    #[test]
    fn requeue_work_puts_events_back_without_counting_an_attempt() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        store.claim_next(at(0)).unwrap().unwrap();
        store.requeue_work(&thread("1.0"), &[a.id], at(10)).unwrap();
        assert!(store.claim_next(at(9)).unwrap().is_none());
        let item = store.claim_next(at(10)).unwrap().unwrap();
        assert_eq!(item.events[0].attempts, 0);
    }

    #[test]
    fn supersede_pending_retires_other_runs_asks_even_without_a_new_one() {
        let store = mem();
        let key = thread("1.0");
        add(&store, event("a", key.clone(), Trust::Other, 0), 0);
        let old_run = Uuid::new_v4();
        let new_run = Uuid::new_v4();
        let old = store
            .insert_proposal(proposal(key.clone(), old_run, vec![], PolicyDecision::Ask))
            .unwrap();
        let mine = store
            .insert_proposal(proposal(key.clone(), new_run, vec![], PolicyDecision::Ask))
            .unwrap();
        // insert_proposal already retired the old one; the run's own asks stay.
        assert_eq!(store.supersede_pending(&key, new_run).unwrap(), 0);
        assert_eq!(
            store.proposal(mine.id).unwrap().unwrap().status,
            ProposalStatus::Pending
        );
        // A later run that asks nothing retires what is still waiting.
        assert_eq!(store.supersede_pending(&key, Uuid::new_v4()).unwrap(), 1);
        let mine = store.proposal(mine.id).unwrap().unwrap();
        assert_eq!(mine.status, ProposalStatus::Superseded);
        assert_eq!(mine.result.as_deref(), Some(SUPERSEDED));
        assert_eq!(
            store.proposal(old.id).unwrap().unwrap().status,
            ProposalStatus::Superseded
        );
    }

    #[test]
    fn retry_never_runs_before_retry_at_even_with_newer_events() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        store.claim_next(at(0)).unwrap().unwrap();
        add(&store, event("b", thread("1.0"), Trust::Other, 5), 95);
        store.retry_work(&thread("1.0"), &[a.id], at(600)).unwrap();
        assert_eq!(conv(&store, &thread("1.0")).due_at, Some(at(600)));

        // A burst due time later than retry_at is kept.
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        store.claim_next(at(0)).unwrap().unwrap();
        add(&store, event("b", thread("1.0"), Trust::Other, 5), 900);
        store.retry_work(&thread("1.0"), &[a.id], at(600)).unwrap();
        assert_eq!(conv(&store, &thread("1.0")).due_at, Some(at(900)));
    }

    #[test]
    fn recover_requeues_interrupted_work_and_fails_work_that_had_proposals() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let b = add(&store, event("b", thread("2.0"), Trust::Other, 0), 0);
        let c = add(&store, event("c", thread("3.0"), Trust::Other, 0), 0);
        let d = add(&store, event("d", thread("4.0"), Trust::Other, 0), 0);
        for _ in 0..4 {
            store.claim_next(at(0)).unwrap().unwrap();
        }
        store
            .finish_work(&thread("4.0"), &[d.id], EventStatus::Done, None)
            .unwrap();
        // Thread 2 got as far as storing a proposal before the crash.
        store
            .insert_proposal(proposal(
                thread("2.0"),
                Uuid::new_v4(),
                vec![b.id],
                PolicyDecision::Ask,
            ))
            .unwrap();
        // Thread 3 had a new event arrive during its run.
        let c2 = add(&store, event("c2", thread("3.0"), Trust::Other, 5), 999);

        assert_eq!(
            store.interrupted_with_proposals().unwrap(),
            vec![thread("2.0")]
        );
        assert_eq!(store.recover_interrupted(at(50)).unwrap(), 2);
        assert!(store.interrupted_with_proposals().unwrap().is_empty());

        let a_now = &store.recent_events(&thread("1.0"), 1).unwrap()[0];
        assert_eq!(
            (a_now.id, a_now.status, a_now.attempts),
            (a.id, EventStatus::New, 0),
            "a restart is not a failed attempt"
        );
        let b_now = &store.recent_events(&thread("2.0"), 1).unwrap()[0];
        assert_eq!(b_now.status, EventStatus::Failed);
        assert_eq!(b_now.error.as_deref(), Some(INTERRUPTED));
        assert_eq!(conv(&store, &thread("2.0")).state, ConversationState::Idle);
        assert_eq!(conv(&store, &thread("4.0")).state, ConversationState::Idle);
        for key in [thread("1.0"), thread("3.0")] {
            let c = conv(&store, &key);
            assert_eq!(c.state, ConversationState::Waiting);
            assert_eq!(c.due_at, Some(at(50)));
        }
        let mut claimed = Vec::new();
        while let Some(item) = store.claim_next(at(50)).unwrap() {
            claimed.push(item);
        }
        assert_eq!(claimed.len(), 2);
        let three = claimed
            .iter()
            .find(|i| i.conversation.key == thread("3.0"))
            .unwrap();
        assert_eq!(ids(&three.events), vec![c.id, c2.id]);
        assert_eq!(store.recover_interrupted(at(60)).unwrap(), 2);
        assert_eq!(store.recover_interrupted(at(70)).unwrap(), 0);
    }

    #[test]
    fn recent_events_returns_the_newest_with_the_newest_last() {
        let store = mem();
        for n in 0..5 {
            add(
                &store,
                event(&format!("e{n}"), thread("1.0"), Trust::Other, n),
                0,
            );
        }
        add(
            &store,
            event("elsewhere", thread("2.0"), Trust::Other, 9),
            0,
        );
        let keys: Vec<String> = store
            .recent_events(&thread("1.0"), 3)
            .unwrap()
            .into_iter()
            .map(|e| e.key.0)
            .collect();
        assert_eq!(keys, vec!["e2", "e3", "e4"]);
        assert!(store.recent_events(&thread("1.0"), 0).unwrap().is_empty());
        assert_eq!(
            store
                .recent_events(&thread("1.0"), usize::MAX)
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn latest_owner_dm_is_the_most_recently_active_on_that_channel() {
        let store = mem();
        assert_eq!(store.latest_owner_dm("D1").unwrap(), None);
        add(
            &store,
            event("a", dm("D1", "100.0"), Trust::Owner, 100),
            100,
        );
        add(
            &store,
            event("b", dm("D1", "9000.0"), Trust::Owner, 9_000),
            9_000,
        );
        add(
            &store,
            event("c", dm("D2", "9500.0"), Trust::Owner, 9_500),
            9_500,
        );
        add(
            &store,
            event("d", thread("9600.0"), Trust::Other, 9_600),
            9_600,
        );
        let latest = store.latest_owner_dm("D1").unwrap().unwrap();
        assert_eq!(latest.key, dm("D1", "9000.0"));
        assert_eq!(latest.last_event_at, at(9_000));
        assert_eq!(latest.lane, Lane::Owner);
        assert_eq!(latest.top_trust, Trust::Owner);
        assert_eq!(store.latest_owner_dm("D3").unwrap(), None);
        // A channel id that looks like a LIKE pattern matches nothing.
        assert_eq!(store.latest_owner_dm("D%").unwrap(), None);
    }

    #[test]
    fn sessions_are_stored_cleared_and_kept_within_their_lane() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let research = session(Lane::Research);
        store.set_session(&thread("1.0"), Some(&research)).unwrap();
        assert_eq!(conv(&store, &thread("1.0")).session, Some(research.clone()));

        // An owner lane session never lands on a research lane conversation.
        store
            .set_session(&thread("1.0"), Some(&session(Lane::Owner)))
            .unwrap();
        assert_eq!(conv(&store, &thread("1.0")).session, Some(research));

        store.set_session(&thread("1.0"), None).unwrap();
        assert_eq!(conv(&store, &thread("1.0")).session, None);
        // Unknown conversations are a no-op.
        store
            .set_session(&thread("9.9"), Some(&session(Lane::Research)))
            .unwrap();
        assert_eq!(store.conversation(&thread("9.9")).unwrap(), None);
    }

    #[test]
    fn promote_moves_research_work_to_the_owner_lane_and_drops_its_session() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let item = store.claim_next(at(0)).unwrap().unwrap();
        store
            .finish_work(&thread("1.0"), &[a.id], EventStatus::Done, None)
            .unwrap();
        assert!(!item.is_promoted());
        store
            .set_session(&thread("1.0"), Some(&session(Lane::Research)))
            .unwrap();

        let promote = store
            .promote(promote_event("do-it", thread("1.0"), 10), at(10))
            .unwrap()
            .expect("promoted");
        let c = conv(&store, &thread("1.0"));
        assert_eq!(c.lane, Lane::Owner);
        assert!(c.promoted);
        assert_eq!(c.session, None);
        assert_eq!(c.state, ConversationState::Waiting);
        assert_eq!(
            c.top_trust,
            Trust::Other,
            "the owner's do it does not change who wrote the conversation"
        );

        // A research session finishing after the promotion cannot attach itself.
        store
            .set_session(&thread("1.0"), Some(&session(Lane::Research)))
            .unwrap();
        assert_eq!(conv(&store, &thread("1.0")).session, None);

        // A second "do it" while the first waits changes nothing.
        assert!(
            store
                .promote(promote_event("do-it-2", thread("1.0"), 11), at(11))
                .unwrap()
                .is_none()
        );

        // An owner DM is already in the owner lane: promote leaves it and its session alone.
        add(&store, event("d", dm("D1", "1.0"), Trust::Owner, 0), 0);
        let owner = session(Lane::Owner);
        store.set_session(&dm("D1", "1.0"), Some(&owner)).unwrap();
        assert!(
            store
                .promote(promote_event("do-it-dm", dm("D1", "1.0"), 12), at(12))
                .unwrap()
                .is_none()
        );
        let d = conv(&store, &dm("D1", "1.0"));
        assert!(!d.promoted);
        assert_eq!(d.session, Some(owner));
        // Only a promote event promotes.
        assert!(
            store
                .promote(
                    event("not-a-promotion", thread("1.0"), Trust::Other, 13),
                    at(13)
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(promote.trust, Trust::Owner);
    }

    #[test]
    fn a_promotion_covers_one_unit_of_work() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let first = store.claim_next(at(0)).unwrap().unwrap();
        let ids: Vec<RowId> = first.events.iter().map(|e| e.id).collect();
        store
            .finish_work(&thread("1.0"), &ids, EventStatus::Done, None)
            .unwrap();
        store
            .promote(promote_event("do-it", thread("1.0"), 10), at(10))
            .unwrap()
            .expect("promoted");

        // The promoted run holds the promote event.
        let run = store.claim_next(at(10)).unwrap().unwrap();
        assert!(run.is_promoted());
        assert_eq!(run.conversation.lane, Lane::Owner);
        let run_ids: Vec<RowId> = run.events.iter().map(|e| e.id).collect();

        // A transient failure puts the promote event back, so the retry is still promoted.
        store.retry_work(&thread("1.0"), &run_ids, at(20)).unwrap();
        assert!(conv(&store, &thread("1.0")).promoted);
        let run = store.claim_next(at(20)).unwrap().unwrap();
        assert!(run.is_promoted());
        let run_ids: Vec<RowId> = run.events.iter().map(|e| e.id).collect();

        // The promoted run stores its owner lane session, and someone writes again meanwhile.
        store
            .set_session(&thread("1.0"), Some(&session(Lane::Owner)))
            .unwrap();
        add(&store, event("b", thread("1.0"), Trust::Other, 25), 25);
        assert_eq!(conv(&store, &thread("1.0")).lane, Lane::Owner);

        // When the promoted run ends, the conversation goes back to the research lane and the
        // owner lane session is dropped.
        store
            .finish_work(&thread("1.0"), &run_ids, EventStatus::Done, None)
            .unwrap();
        let c = conv(&store, &thread("1.0"));
        assert!(!c.promoted);
        assert_eq!(c.lane, Lane::Research);
        assert_eq!(c.session, None);
        assert_eq!(c.top_trust, Trust::Other);
        assert_eq!(c.state, ConversationState::Waiting);

        // The later message runs in the research lane, without the owner's say.
        let later = store.claim_next(at(30)).unwrap().unwrap();
        assert!(!later.is_promoted());
        assert_eq!(later.conversation.lane, Lane::Research);
        assert_eq!(
            later
                .events
                .iter()
                .map(|e| e.key.0.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );
        let later_ids: Vec<RowId> = later.events.iter().map(|e| e.id).collect();
        store
            .finish_work(&thread("1.0"), &later_ids, EventStatus::Done, None)
            .unwrap();

        // The owner can promote again, and a failed promoted run also ends the promotion.
        store
            .promote(promote_event("do-it-again", thread("1.0"), 40), at(40))
            .unwrap()
            .expect("promoted again");
        let run = store.claim_next(at(40)).unwrap().unwrap();
        let run_ids: Vec<RowId> = run.events.iter().map(|e| e.id).collect();
        store
            .finish_work(&thread("1.0"), &run_ids, EventStatus::Failed, Some("boom"))
            .unwrap();
        let c = conv(&store, &thread("1.0"));
        assert!(!c.promoted);
        assert_eq!(c.lane, Lane::Research);
    }

    #[test]
    fn an_interrupted_promotion_ends_when_its_event_fails_and_survives_a_requeue() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let first = store.claim_next(at(0)).unwrap().unwrap();
        let ids: Vec<RowId> = first.events.iter().map(|e| e.id).collect();
        store
            .finish_work(&thread("1.0"), &ids, EventStatus::Done, None)
            .unwrap();
        store
            .promote(promote_event("do-it", thread("1.0"), 10), at(10))
            .unwrap()
            .expect("promoted");
        store.claim_next(at(10)).unwrap().unwrap();

        // Interrupted before any proposal: the promote event is requeued and stays promoted.
        store.recover_interrupted(at(20)).unwrap();
        let c = conv(&store, &thread("1.0"));
        assert!(c.promoted);
        assert_eq!(c.lane, Lane::Owner);

        // Interrupted after it made proposals: the event fails, and so the promotion ends.
        let run = store.claim_next(at(20)).unwrap().unwrap();
        let promote = run.events.iter().find(|e| e.key.0 == "do-it").unwrap();
        store
            .insert_proposal(proposal(
                thread("1.0"),
                Uuid::new_v4(),
                vec![promote.id],
                PolicyDecision::Ask,
            ))
            .unwrap();
        store.recover_interrupted(at(30)).unwrap();
        let c = conv(&store, &thread("1.0"));
        assert!(!c.promoted);
        assert_eq!(c.lane, Lane::Research);
    }

    #[test]
    fn least_trusted_author_ignores_the_promotion_and_prefers_the_newest() {
        let store = mem();
        assert_eq!(store.least_trusted_author(&thread("1.0")).unwrap(), None);
        add(&store, event("t", thread("1.0"), Trust::Trusted, 0), 0);
        add(&store, event("o1", thread("1.0"), Trust::Other, 1), 1);
        add(&store, event("o2", thread("1.0"), Trust::Other, 2), 2);
        add(&store, event("t2", thread("1.0"), Trust::Trusted, 3), 3);
        let author = store.least_trusted_author(&thread("1.0")).unwrap().unwrap();
        assert_eq!(author.key.0, "o2");
        store
            .promote(promote_event("do-it", thread("1.0"), 4), at(4))
            .unwrap()
            .expect("promoted");
        let author = store.least_trusted_author(&thread("1.0")).unwrap().unwrap();
        assert_eq!(author.key.0, "o2", "the owner's do it is never the author");
    }

    #[test]
    fn set_card_remembers_the_one_card() {
        let store = mem();
        add(&store, event("a", mr(), Trust::Trusted, 0), 0);
        let card = MessageRef {
            channel: "D1".into(),
            ts: "1700.1".into(),
        };
        store.set_card(&mr(), &card).unwrap();
        assert_eq!(conv(&store, &mr()).card, Some(card));
        let moved = MessageRef {
            channel: "D1".into(),
            ts: "1700.2".into(),
        };
        store.set_card(&mr(), &moved).unwrap();
        assert_eq!(conv(&store, &mr()).card, Some(moved));
    }

    // -----------------------------------------------------------------------------------------
    // Proposals
    // -----------------------------------------------------------------------------------------

    #[test]
    fn insert_proposal_round_trips_and_takes_status_from_the_decision() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let b = add(&store, event("b", thread("1.0"), Trust::Other, 1), 0);
        let mut new = proposal(
            thread("1.0"),
            Uuid::new_v4(),
            vec![b.id, a.id, b.id],
            PolicyDecision::Ask,
        );
        new.prepared = Some(PreparedChange {
            project: ProjectInfo {
                id: 7,
                path: "group/repo".into(),
                ssh_url: "git@example.test:group/repo.git".into(),
                default_branch: "main".into(),
            },
            worktree: PathBuf::from("/tmp/wt"),
            branch: "standin/fix".into(),
            base_branch: "main".into(),
            commit_sha: "abc".into(),
            base_sha: None,
            commit_message: "fix: thing".into(),
            diff_stat: " a.rs | 2 +-".into(),
            files: vec!["a.rs".into()],
        });
        let before = Utc::now();
        let stored = store.insert_proposal(new.clone()).unwrap();
        assert_eq!(stored.status, ProposalStatus::Pending);
        assert_eq!(
            stored.event_ids,
            vec![b.id, a.id],
            "order kept, duplicates dropped"
        );
        assert_eq!(stored.conversation, new.conversation);
        assert_eq!(stored.run_id, new.run_id);
        assert_eq!(stored.lane, new.lane);
        assert_eq!(stored.trust, new.trust);
        assert_eq!(stored.draft, new.draft);
        assert_eq!(stored.prepared, new.prepared);
        assert_eq!(stored.requested_by, new.requested_by);
        assert_eq!(stored.decision, new.decision);
        assert_eq!(stored.reason, new.reason);
        assert_eq!(stored.version, new.version);
        assert_eq!(stored.expires_at, new.expires_at);
        assert_eq!(stored.result, None);
        assert!(stored.created_at >= before);
        assert_eq!(store.proposal(stored.id).unwrap(), Some(stored.clone()));
        assert_eq!(store.proposal(9_999).unwrap(), None);

        let auto = store
            .insert_proposal(proposal(
                thread("1.0"),
                new.run_id,
                vec![a.id],
                PolicyDecision::Auto,
            ))
            .unwrap();
        assert_eq!(auto.status, ProposalStatus::Approved);
        let refused = store
            .insert_proposal(proposal(
                thread("1.0"),
                new.run_id,
                vec![],
                PolicyDecision::Refuse,
            ))
            .unwrap();
        assert_eq!(refused.status, ProposalStatus::Refused);
        assert!(refused.event_ids.is_empty());
    }

    #[test]
    fn a_proposal_must_name_stored_events_and_conversations() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let bad_event = proposal(
            thread("1.0"),
            Uuid::new_v4(),
            vec![4_242],
            PolicyDecision::Ask,
        );
        assert!(matches!(
            store.insert_proposal(bad_event),
            Err(StoreError::Sqlite(_))
        ));
        let bad_conversation = proposal(thread("8.8"), Uuid::new_v4(), vec![], PolicyDecision::Ask);
        assert!(store.insert_proposal(bad_conversation).is_err());
        // Nothing half-written stays behind.
        assert!(
            store
                .proposals_with_status(ProposalStatus::Pending)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_newer_run_supersedes_the_pending_card_of_its_conversation() {
        let store = mem();
        let a = add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        add(&store, event("x", thread("2.0"), Trust::Other, 0), 0);
        let run1 = Uuid::new_v4();
        let p1 = store
            .insert_proposal(proposal(
                thread("1.0"),
                run1,
                vec![a.id],
                PolicyDecision::Ask,
            ))
            .unwrap();
        // One run may propose several actions; they share one card.
        let p2 = store
            .insert_proposal(proposal(
                thread("1.0"),
                run1,
                vec![a.id],
                PolicyDecision::Ask,
            ))
            .unwrap();
        let elsewhere = store
            .insert_proposal(proposal(
                thread("2.0"),
                Uuid::new_v4(),
                vec![],
                PolicyDecision::Ask,
            ))
            .unwrap();
        assert_eq!(
            proposal_ids(store.pending_for(&thread("1.0")).unwrap()),
            vec![p1.id, p2.id]
        );

        // An automatic answer from a later run does not take the card away.
        store
            .insert_proposal(proposal(
                thread("1.0"),
                Uuid::new_v4(),
                vec![],
                PolicyDecision::Auto,
            ))
            .unwrap();
        assert_eq!(store.pending_for(&thread("1.0")).unwrap().len(), 2);

        let mut next = proposal(
            thread("1.0"),
            Uuid::new_v4(),
            vec![a.id],
            PolicyDecision::Ask,
        );
        next.version = 2;
        let p3 = store.insert_proposal(next).unwrap();
        assert_eq!(
            proposal_ids(store.pending_for(&thread("1.0")).unwrap()),
            vec![p3.id]
        );
        for old in [p1.id, p2.id] {
            let old = store.proposal(old).unwrap().unwrap();
            assert_eq!(old.status, ProposalStatus::Superseded);
            assert_eq!(old.result.as_deref(), Some(SUPERSEDED));
        }
        assert_eq!(
            store.proposal(elsewhere.id).unwrap().unwrap().status,
            ProposalStatus::Pending
        );
    }

    #[test]
    fn transition_proposal_is_a_compare_and_set() {
        use ProposalStatus::*;
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let p = store
            .insert_proposal(proposal(
                thread("1.0"),
                Uuid::new_v4(),
                vec![],
                PolicyDecision::Ask,
            ))
            .unwrap();
        assert!(
            store
                .transition_proposal(p.id, Pending, Approved, None)
                .unwrap()
        );
        assert!(
            !store
                .transition_proposal(p.id, Pending, Approved, None)
                .unwrap()
        );
        assert!(
            !store
                .transition_proposal(p.id, Pending, Rejected, None)
                .unwrap()
        );
        assert_eq!(store.proposal(p.id).unwrap().unwrap().status, Approved);
        assert!(
            store
                .transition_proposal(p.id, Approved, Failed, Some("network"))
                .unwrap()
        );
        // A transition without a result keeps the earlier one.
        assert!(
            store
                .transition_proposal(p.id, Failed, Approved, None)
                .unwrap()
        );
        assert_eq!(
            store.proposal(p.id).unwrap().unwrap().result.as_deref(),
            Some("network")
        );
        assert!(
            store
                .transition_proposal(p.id, Approved, Executed, Some("posted"))
                .unwrap()
        );
        let done = store.proposal(p.id).unwrap().unwrap();
        assert_eq!(
            (done.status, done.result.as_deref()),
            (Executed, Some("posted"))
        );
        assert!(
            !store
                .transition_proposal(9_999, Pending, Approved, None)
                .unwrap()
        );
    }

    #[test]
    fn set_proposal_text_only_edits_pending_text_actions() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let run = Uuid::new_v4();
        let p = store
            .insert_proposal(proposal(thread("1.0"), run, vec![], PolicyDecision::Ask))
            .unwrap();
        let edited_text = "Edited \"text\" with ünïcode and '; DROP TABLE audit; --";
        assert!(store.set_proposal_text(p.id, edited_text).unwrap());
        let edited = store.proposal(p.id).unwrap().unwrap();
        assert_eq!(edited.draft.text.as_deref(), Some(edited_text));
        assert_eq!(
            edited.draft.questions, p.draft.questions,
            "the rest is untouched"
        );
        assert_eq!(edited.draft.evidence, p.draft.evidence);

        let mut push = proposal(thread("1.0"), run, vec![], PolicyDecision::Ask);
        push.draft = draft(ActionKind::PushStandinBranch, None);
        let push = store.insert_proposal(push).unwrap();
        assert!(!store.set_proposal_text(push.id, "sneaky").unwrap());
        assert_eq!(store.proposal(push.id).unwrap().unwrap().draft.text, None);

        store
            .transition_proposal(
                p.id,
                ProposalStatus::Pending,
                ProposalStatus::Approved,
                None,
            )
            .unwrap();
        assert!(!store.set_proposal_text(p.id, "too late").unwrap());
        assert!(!store.set_proposal_text(9_999, "nobody").unwrap());
    }

    #[test]
    fn proposals_are_listed_by_status_and_conversation_oldest_first() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        add(&store, event("b", thread("2.0"), Trust::Other, 0), 0);
        let run = Uuid::new_v4();
        let p1 = store
            .insert_proposal(proposal(thread("1.0"), run, vec![], PolicyDecision::Ask))
            .unwrap();
        let p2 = store
            .insert_proposal(proposal(
                thread("2.0"),
                Uuid::new_v4(),
                vec![],
                PolicyDecision::Ask,
            ))
            .unwrap();
        let p3 = store
            .insert_proposal(proposal(thread("1.0"), run, vec![], PolicyDecision::Ask))
            .unwrap();
        store
            .insert_proposal(proposal(thread("1.0"), run, vec![], PolicyDecision::Auto))
            .unwrap();
        assert_eq!(
            proposal_ids(
                store
                    .proposals_with_status(ProposalStatus::Pending)
                    .unwrap()
            ),
            vec![p1.id, p2.id, p3.id]
        );
        assert_eq!(
            proposal_ids(store.pending_for(&thread("1.0")).unwrap()),
            vec![p1.id, p3.id]
        );
        assert_eq!(
            store
                .proposals_with_status(ProposalStatus::Approved)
                .unwrap()
                .len(),
            1
        );
        assert!(store.pending_for(&mr()).unwrap().is_empty());
    }

    #[test]
    fn expire_proposals_marks_only_overdue_pending_ones() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let run = Uuid::new_v4();
        let mut early = proposal(thread("1.0"), run, vec![], PolicyDecision::Ask);
        early.expires_at = at(100);
        let early = store.insert_proposal(early).unwrap();
        let mut late = proposal(thread("1.0"), run, vec![], PolicyDecision::Ask);
        late.expires_at = at(200);
        let late = store.insert_proposal(late).unwrap();
        let mut approved = proposal(thread("1.0"), run, vec![], PolicyDecision::Auto);
        approved.expires_at = at(50);
        let approved = store.insert_proposal(approved).unwrap();

        assert!(
            store.expire_proposals(at(100)).unwrap().is_empty(),
            "only strictly before now"
        );
        let expired = store.expire_proposals(at(150)).unwrap();
        assert_eq!(proposal_ids(expired.clone()), vec![early.id]);
        assert_eq!(expired[0].status, ProposalStatus::Expired);
        assert!(store.expire_proposals(at(150)).unwrap().is_empty());
        assert_eq!(
            store.proposal(late.id).unwrap().unwrap().status,
            ProposalStatus::Pending
        );
        assert_eq!(
            store.proposal(approved.id).unwrap().unwrap().status,
            ProposalStatus::Approved
        );
        // An expired proposal can no longer be approved by a late tap.
        assert!(
            !store
                .transition_proposal(
                    early.id,
                    ProposalStatus::Pending,
                    ProposalStatus::Approved,
                    None
                )
                .unwrap()
        );
    }

    // -----------------------------------------------------------------------------------------
    // Cursors, cache, runs and audit
    // -----------------------------------------------------------------------------------------

    #[test]
    fn cursors_are_upserted() {
        let store = mem();
        assert_eq!(store.cursor("slack.sweep").unwrap(), None);
        store.set_cursor("slack.sweep", "1").unwrap();
        store.set_cursor("slack.sweep", "2").unwrap();
        store.set_cursor("gitlab.todos", "").unwrap();
        assert_eq!(store.cursor("slack.sweep").unwrap().as_deref(), Some("2"));
        assert_eq!(store.cursor("gitlab.todos").unwrap().as_deref(), Some(""));
    }

    #[test]
    fn the_cache_answers_only_for_the_stored_version() {
        let store = mem();
        let key = "mr:group/repo!12";
        assert_eq!(store.cached(key, "sha1").unwrap(), None);
        store.put_cached(key, "sha1", "pack one").unwrap();
        assert_eq!(
            store.cached(key, "sha1").unwrap().as_deref(),
            Some("pack one")
        );
        assert_eq!(store.cached(key, "sha2").unwrap(), None);
        store.put_cached(key, "sha2", "pack two").unwrap();
        assert_eq!(store.cached(key, "sha1").unwrap(), None);
        assert_eq!(
            store.cached(key, "sha2").unwrap().as_deref(),
            Some("pack two")
        );
    }

    #[test]
    fn prune_deletes_old_idle_history_and_keeps_open_work_and_the_audit() {
        let store = mem();
        // Old and settled: its event, its rejected proposal and the link between them go.
        let old = skip(&store, event("old", thread("1.0"), Trust::Other, 10), 10);
        let rejected = store
            .insert_proposal(proposal(
                thread("1.0"),
                Uuid::new_v4(),
                vec![old.id],
                PolicyDecision::Ask,
            ))
            .unwrap();
        assert!(
            store
                .transition_proposal(
                    rejected.id,
                    ProposalStatus::Pending,
                    ProposalStatus::Rejected,
                    None
                )
                .unwrap()
        );
        // Old, but its card still waits for a tap.
        skip(&store, event("card", thread("2.0"), Trust::Other, 10), 10);
        let pending = store
            .insert_proposal(proposal(
                thread("2.0"),
                Uuid::new_v4(),
                vec![],
                PolicyDecision::Ask,
            ))
            .unwrap();
        // Old, but its event still waits to run.
        add(&store, event("waiting", mr(), Trust::Other, 10), 10);
        // Recent.
        skip(&store, event("new", thread("3.0"), Trust::Other, 500), 500);
        // Written long ago but only received now, like a todo in the first GitLab poll.
        let baseline = NewEvent {
            received_at: at(500),
            ..event("baseline", thread("4.0"), Trust::Other, 10)
        };
        skip(&store, baseline, 500);
        store.record_run(&run(0.5, 100)).unwrap();
        store.record_run(&run(0.25, 1000)).unwrap();
        store.append_audit(&audit("kept", 10)).unwrap();

        assert_eq!(store.prune_before(at(200)).unwrap(), 1);

        assert!(store.conversation(&thread("1.0")).unwrap().is_none());
        assert!(store.proposal(rejected.id).unwrap().is_none());
        assert!(store.conversation(&thread("2.0")).unwrap().is_some());
        assert!(store.proposal(pending.id).unwrap().is_some());
        assert!(store.conversation(&mr()).unwrap().is_some());
        assert!(store.conversation(&thread("3.0")).unwrap().is_some());
        assert!(store.conversation(&thread("4.0")).unwrap().is_some());
        // GitLab lists the same pending todo again: its key is still known, so it stays handled.
        assert!(store.has_event(&EventKey("old".into())).unwrap());
        assert!(
            store
                .insert_event(
                    event("old", thread("1.0"), Trust::Other, 10),
                    EventStatus::New,
                    at(900)
                )
                .unwrap()
                .is_none()
        );
        assert!(store.conversation(&thread("1.0")).unwrap().is_none());
        let usage = store.usage_since(at(0)).unwrap();
        assert_eq!((usage.runs, usage.cost_usd), (1, 0.25));
        assert_eq!(store.recent_audit(10).unwrap().len(), 1);
        // Running it again finds nothing more.
        assert_eq!(store.prune_before(at(200)).unwrap(), 0);
    }

    #[test]
    fn prune_deletes_cache_entries_written_before_the_cutoff() {
        let store = mem();
        store.put_cached("pack", "v1", "text").unwrap();
        store
            .prune_before(Utc::now() - chrono::Duration::days(1))
            .unwrap();
        assert!(store.cached("pack", "v1").unwrap().is_some());
        store
            .prune_before(Utc::now() + chrono::Duration::days(1))
            .unwrap();
        assert!(store.cached("pack", "v1").unwrap().is_none());
    }

    #[test]
    fn usage_counts_runs_and_spend_since_a_time() {
        let store = mem();
        assert_eq!(store.usage_since(at(0)).unwrap(), Usage::default());
        store.record_run(&run(0.50, 100)).unwrap();
        store.record_run(&run(0.25, 200)).unwrap();
        let mut failed = run(0.10, 300);
        failed.ok = false;
        failed.error = Some("budget".into());
        failed.session_id = None;
        store.record_run(&failed).unwrap();

        let all = store.usage_since(at(0)).unwrap();
        assert_eq!(all.runs, 3);
        assert!((all.cost_usd - 0.85).abs() < 1e-9);
        let late = store.usage_since(at(200)).unwrap();
        assert_eq!(late.runs, 2, "the boundary is included");
        assert!((late.cost_usd - 0.35).abs() < 1e-9);
        assert_eq!(store.usage_since(at(301)).unwrap().runs, 0);
    }

    #[test]
    fn recording_the_same_run_twice_counts_it_once() {
        let store = mem();
        let mut r = run(0.50, 100);
        store.record_run(&r).unwrap();
        r.cost_usd = 0.75;
        store.record_run(&r).unwrap();
        let usage = store.usage_since(at(0)).unwrap();
        assert_eq!(usage.runs, 1);
        assert!((usage.cost_usd - 0.75).abs() < 1e-9);
    }

    #[test]
    fn bad_costs_never_lower_the_daily_spend() {
        let store = mem();
        store.record_run(&run(1.0, 100)).unwrap();
        store.record_run(&run(-5.0, 100)).unwrap();
        store.record_run(&run(f64::NAN, 100)).unwrap();
        let usage = store.usage_since(at(0)).unwrap();
        assert_eq!(usage.runs, 3);
        assert!((usage.cost_usd - 1.0).abs() < 1e-9);
        store.record_run(&run(f64::INFINITY, 100)).unwrap();
        assert!(store.usage_since(at(0)).unwrap().cost_usd.is_infinite());
    }

    #[test]
    fn audit_is_append_only_and_read_newest_first() {
        let store = mem();
        store.append_audit(&audit("first", 1)).unwrap();
        let mut second = audit("second", 2);
        second.proposal_id = None;
        second.approver = Approver::Policy;
        second.outcome = AuditOutcome::Stale;
        store.append_audit(&second).unwrap();
        store.append_audit(&audit("third", 3)).unwrap();

        let recent = store.recent_audit(2).unwrap();
        assert_eq!(
            recent.iter().map(|e| e.detail.as_str()).collect::<Vec<_>>(),
            vec!["third", "second"]
        );
        assert_eq!(recent[1], second);
        assert_eq!(store.recent_audit(10).unwrap()[2], audit("first", 1));

        // Even raw SQL cannot change or remove an entry.
        assert!(
            store
                .conn
                .execute("UPDATE audit SET detail = 'rewritten'", [])
                .is_err()
        );
        assert!(store.conn.execute("DELETE FROM audit", []).is_err());
        assert_eq!(store.recent_audit(10).unwrap().len(), 3);
        assert_eq!(store.recent_audit(10).unwrap()[2].detail, "first");
    }

    // -----------------------------------------------------------------------------------------
    // Robustness
    // -----------------------------------------------------------------------------------------

    #[test]
    fn corrupt_rows_are_errors_not_panics() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        let corrupt = |sql: &str| {
            store.conn.execute(sql, []).unwrap();
        };
        corrupt("UPDATE events SET status = 'exploded'");
        assert!(matches!(
            store.recent_events(&thread("1.0"), 5),
            Err(StoreError::Corrupt(_))
        ));
        corrupt("UPDATE events SET status = 'new', payload = '{not json'");
        assert!(matches!(
            store.recent_events(&thread("1.0"), 5),
            Err(StoreError::Corrupt(_))
        ));
        assert!(matches!(
            store.claim_next(at(0)),
            Err(StoreError::Corrupt(_))
        ));
        corrupt("UPDATE conversations SET last_event_at = 'soon'");
        assert!(matches!(
            store.conversation(&thread("1.0")),
            Err(StoreError::Corrupt(_))
        ));
        corrupt("UPDATE events SET attempts = -1");
        assert!(store.recent_events(&thread("1.0"), 5).is_err());
    }

    #[test]
    fn a_failed_claim_leaves_nothing_half_done() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        store
            .conn
            .execute("UPDATE events SET payload = '{not json'", [])
            .unwrap();
        assert!(store.claim_next(at(0)).is_err());
        assert_eq!(store.count_events(EventStatus::New).unwrap(), 1);
        let state: String = store
            .conn
            .query_row("SELECT state FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "waiting");
    }

    #[test]
    fn a_waiting_conversation_without_events_is_repaired_on_claim() {
        let store = mem();
        add(&store, event("a", thread("1.0"), Trust::Other, 0), 0);
        add(&store, event("b", thread("2.0"), Trust::Other, 0), 10);
        store
            .conn
            .execute("UPDATE events SET status = 'done' WHERE key = 'a'", [])
            .unwrap();
        let item = store.claim_next(at(10)).unwrap().unwrap();
        assert_eq!(item.conversation.key, thread("2.0"));
        assert_eq!(conv(&store, &thread("1.0")).state, ConversationState::Idle);
    }

    #[test]
    fn two_connections_never_claim_the_same_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("standin.db");
        let one = SqliteStore::open(&path).unwrap();
        let two = SqliteStore::open(&path).unwrap();
        for n in 0..6 {
            add(
                &one,
                event(&format!("e{n}"), thread(&format!("{n}.0")), Trust::Other, 0),
                0,
            );
        }
        let mut seen = Vec::new();
        loop {
            let a = one.claim_next(at(0)).unwrap();
            let b = two.claim_next(at(0)).unwrap();
            if a.is_none() && b.is_none() {
                break;
            }
            seen.extend(a.into_iter().chain(b).map(|i| i.conversation.key));
        }
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(seen.len(), 6);
        assert_eq!(unique.len(), 6);
        // The second connection sees the first one's writes.
        assert_eq!(two.count_events(EventStatus::Processing).unwrap(), 6);
    }

    #[test]
    fn every_conversation_key_kind_round_trips() {
        let store = mem();
        let keys = [
            thread("1.0"),
            dm("D1", "2.0"),
            mr(),
            ConversationKey::Issue {
                project: "group/sub/repo".into(),
                iid: 3,
            },
        ];
        for (n, key) in keys.iter().enumerate() {
            add(
                &store,
                event(&format!("e{n}"), key.clone(), Trust::Other, 0),
                0,
            );
            assert_eq!(&conv(&store, key).key, key);
            assert_eq!(&store.recent_events(key, 1).unwrap()[0].conversation, key);
        }
    }
}
