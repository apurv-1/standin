//! SQLite state.
//!
//! Owner: the store engineer.
//! Implements `traits::Store` with `SqliteStore`.
//!
//! Tables (schema version 1, created by `migrate`):
//! - `events`: one row per `EventKey` (unique), with kind, conversation, trust, sender and payload
//!   as JSON, status, attempts, error, and times.
//! - `conversations`: one row per `ConversationKey`, with lane, top trust, promoted flag, state,
//!   `due_at`, the session as JSON, the card ref, and times. Work waits here, not in memory.
//! - `proposals`: the stored `Proposal`s, draft and prepared change as JSON. Status changes go
//!   through `transition_proposal` only, which is a compare-and-set.
//! - `cursors`: key and value text, for poll positions and the first-poll baseline flags.
//! - `cache`: context pack pieces by key and version.
//! - `runs`: one `RunRecord` per Claude run, for the daily caps.
//! - `audit`: append-only. No UPDATE or DELETE statement ever touches it, and a trigger enforces
//!   that.
//!
//! Rules ported from v1 `src/store.ts`:
//! - Times are stored as RFC 3339 UTC text.
//! - `claim_next` runs in one immediate transaction, so two workers never claim the same
//!   conversation.
//! - WAL mode, `foreign_keys = ON`, `busy_timeout` of 5 seconds.
//! - The database file is created with mode 0600.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::path::Path;

use rusqlite::Connection;

use crate::model::*;
use crate::traits::{Store, StoreError};

/// The schema version `migrate` brings a database to.
pub const SCHEMA_VERSION: u32 = 1;

/// The SQLite store. Holds one connection; the daemon is single-threaded.
pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    /// Opens or creates the database at `path` and migrates it.
    pub fn open(path: &Path) -> Result<SqliteStore, StoreError> {
        todo!()
    }

    /// An in-memory database, migrated. For tests in any module.
    pub fn open_in_memory() -> Result<SqliteStore, StoreError> {
        todo!()
    }

    /// Creates or upgrades the schema to `SCHEMA_VERSION`.
    fn migrate(conn: &Connection) -> Result<(), StoreError> {
        todo!()
    }
}

impl Store for SqliteStore {
    fn insert_event(
        &self,
        event: NewEvent,
        status: EventStatus,
        due_at: Timestamp,
    ) -> Result<Option<Event>, StoreError> {
        todo!()
    }

    fn has_event(&self, key: &EventKey) -> Result<bool, StoreError> {
        todo!()
    }

    fn count_events(&self, status: EventStatus) -> Result<u64, StoreError> {
        todo!()
    }

    fn claim_next(&self, now: Timestamp) -> Result<Option<WorkItem>, StoreError> {
        todo!()
    }

    fn finish_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        status: EventStatus,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        todo!()
    }

    fn retry_work(
        &self,
        conversation: &ConversationKey,
        event_ids: &[RowId],
        retry_at: Timestamp,
    ) -> Result<(), StoreError> {
        todo!()
    }

    fn recover_interrupted(&self, now: Timestamp) -> Result<u64, StoreError> {
        todo!()
    }

    fn recent_events(
        &self,
        conversation: &ConversationKey,
        limit: usize,
    ) -> Result<Vec<Event>, StoreError> {
        todo!()
    }

    fn conversation(&self, key: &ConversationKey) -> Result<Option<Conversation>, StoreError> {
        todo!()
    }

    fn latest_owner_dm(&self, channel: &str) -> Result<Option<Conversation>, StoreError> {
        todo!()
    }

    fn set_session(
        &self,
        key: &ConversationKey,
        session: Option<&SessionRef>,
    ) -> Result<(), StoreError> {
        todo!()
    }

    fn promote(&self, key: &ConversationKey) -> Result<(), StoreError> {
        todo!()
    }

    fn set_card(&self, key: &ConversationKey, card: &MessageRef) -> Result<(), StoreError> {
        todo!()
    }

    fn insert_proposal(&self, proposal: NewProposal) -> Result<Proposal, StoreError> {
        todo!()
    }

    fn proposal(&self, id: RowId) -> Result<Option<Proposal>, StoreError> {
        todo!()
    }

    fn transition_proposal(
        &self,
        id: RowId,
        from: ProposalStatus,
        to: ProposalStatus,
        result: Option<&str>,
    ) -> Result<bool, StoreError> {
        todo!()
    }

    fn set_proposal_text(&self, id: RowId, text: &str) -> Result<bool, StoreError> {
        todo!()
    }

    fn proposals_with_status(&self, status: ProposalStatus) -> Result<Vec<Proposal>, StoreError> {
        todo!()
    }

    fn pending_for(&self, key: &ConversationKey) -> Result<Vec<Proposal>, StoreError> {
        todo!()
    }

    fn expire_proposals(&self, now: Timestamp) -> Result<Vec<Proposal>, StoreError> {
        todo!()
    }

    fn cursor(&self, key: &str) -> Result<Option<String>, StoreError> {
        todo!()
    }

    fn set_cursor(&self, key: &str, value: &str) -> Result<(), StoreError> {
        todo!()
    }

    fn cached(&self, key: &str, version: &str) -> Result<Option<String>, StoreError> {
        todo!()
    }

    fn put_cached(&self, key: &str, version: &str, value: &str) -> Result<(), StoreError> {
        todo!()
    }

    fn record_run(&self, run: &RunRecord) -> Result<(), StoreError> {
        todo!()
    }

    fn usage_since(&self, since: Timestamp) -> Result<Usage, StoreError> {
        todo!()
    }

    fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError> {
        todo!()
    }

    fn recent_audit(&self, limit: usize) -> Result<Vec<AuditEntry>, StoreError> {
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_version_is_set() {
        assert_eq!(SCHEMA_VERSION, 1);
    }
}
