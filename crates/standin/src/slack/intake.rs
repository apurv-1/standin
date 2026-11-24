//! Slack intake: from messages to events.
//!
//! Owner: the Slack engineer.
//! Implements no trait. Consumes `traits::SlackApi` (sweep, names, permalinks) and
//! `traits::Store` (DM conversation splitting, sweep cursor).
//!
//! Rules:
//! - Owner tier only for a message in the owner's DM with the bot whose user id, team id and DM
//!   channel id all match. Nothing in the text can raise a tier.
//! - Trusted tier for user ids in `trust.people`; everyone else, every bot, and every message with
//!   a `bot_id` or a subtype is `Other`.
//! - Outside the owner's DM, a message is kept only when it mentions the owner (`<@U...>`) or a
//!   listed group (`<@S...>` or `<!subteam^S...>`). The owner's own messages are dropped.
//! - Message edits, deletions, joins and other subtypes are dropped.
//! - Field shapes are checked as in v1 `isValidMention`: channel ids match `^[CDG][A-Z0-9]+$`, ts
//!   values match `^\d+\.\d+$`, text is 1 to 40000 characters, and anything dated more than 60
//!   seconds in the future is dropped.
//! - Owner DM text that is exactly a command word (`pause`, `resume`, `status`, `budget`, `log`,
//!   or `do it` for promote), ignoring case and surrounding space, becomes `OwnerCommand`.
//! - DMs over `MAX_INSTRUCTION_CHARS` are not instructions; the daemon tells the owner.
//! - Event keys are `EventKey::slack(channel, ts)` for every delivery, so the socket and the sweep
//!   deduplicate each other.
//! - The sweep runs `search.messages` for the owner and each group with a lookback of
//!   `poll.slack_sweep_lookback_hours`. Slack's `after:` works on whole days and leaves out the
//!   named day, so the query starts two days back and results are filtered by ts afterwards.
//!   On the very first sweep, everything found is stored as `Skipped`, so no backlog is worked.

#![allow(unused_variables, dead_code)] // Stubs: remove once implemented.

use std::collections::HashSet;

use crate::model::{
    Actor, ConversationKey, MentionTarget, NewEvent, OwnerCommand, SlackDelivery, SlackMessage,
    Timestamp, Trust,
};
use crate::traits::{ApiError, SlackApi, Store, StoreError};

/// Owner DMs longer than this are refused as instructions.
pub const MAX_INSTRUCTION_CHARS: usize = 4000;
/// The cursor key holding the ts of the newest message the sweep has seen.
pub const SWEEP_CURSOR: &str = "slack_sweep_since";

/// Who the owner is, for verifying messages. Built once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeContext {
    pub owner_user_id: String,
    pub owner_team_id: String,
    /// The owner's DM channel with the bot.
    pub owner_dm_channel: String,
    /// The bot's own user id, so its messages are never taken as input.
    pub bot_user_id: String,
    pub group_ids: Vec<String>,
    /// Slack user ids from `trust.people`.
    pub trusted: HashSet<String>,
}

/// What intake decided about one message.
#[derive(Debug, Clone, PartialEq)]
pub enum Classified {
    /// Becomes an event.
    Event(Box<NewEvent>),
    /// An owner DM over `MAX_INSTRUCTION_CHARS`. The daemon tells the owner.
    TooLong { chars: usize },
    /// Not for standin. The reason is for debug logs.
    Ignored(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub enum IntakeError {
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Finds which mention, if any, the raw text makes: the owner first, then the first listed group.
pub fn mention_target(
    text: &str,
    owner_user_id: &str,
    group_ids: &[String],
) -> Option<MentionTarget> {
    todo!()
}

/// The trust tier of a message, from ids only.
pub fn trust_of(message: &SlackMessage, team_id: &str, ctx: &IntakeContext) -> Trust {
    todo!()
}

/// Parses an owner DM command. `None` for any other text, which is an instruction.
pub fn parse_command(text: &str) -> Option<OwnerCommand> {
    todo!()
}

/// True when every field has the shape standin needs. A message that fails is dropped.
pub fn is_well_formed(message: &SlackMessage, now: Timestamp) -> bool {
    todo!()
}

/// The conversation of an owner DM: continues `latest` when its last event is less than
/// `DM_SPLIT_AFTER` before `at`, otherwise starts `dm:<channel>:<ts>`.
pub fn owner_dm_conversation(
    channel: &str,
    ts: &str,
    at: Timestamp,
    latest: Option<&crate::model::Conversation>,
) -> ConversationKey {
    todo!()
}

/// Parses a Slack ts ("1700000000.000100") into a time. `None` for a malformed ts.
pub fn ts_to_time(ts: &str) -> Option<Timestamp> {
    todo!()
}

/// One message with what the caller already resolved about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Incoming {
    pub message: SlackMessage,
    pub delivery: SlackDelivery,
    /// The team the message was delivered for.
    pub team_id: String,
    /// The resolved author.
    pub author: Actor,
    /// "#name", or empty for a DM or group DM.
    pub channel_name: String,
}

/// Classifies one message. Uses the store only to find the current owner DM conversation.
pub fn classify(
    incoming: &Incoming,
    ctx: &IntakeContext,
    store: &dyn Store,
    now: Timestamp,
) -> Result<Classified, StoreError> {
    todo!()
}

/// The `search.messages` query for one id, starting two days before `after`.
pub fn sweep_query(id: &str, after: Timestamp) -> String {
    todo!()
}

/// Runs one safety sweep and returns the events found, already classified. The caller inserts
/// them; on the first sweep (no `SWEEP_CURSOR` yet) the caller stores them as `Skipped`.
pub async fn sweep(
    api: &dyn SlackApi,
    store: &dyn Store,
    ctx: &IntakeContext,
    lookback_hours: u32,
    now: Timestamp,
) -> Result<Vec<NewEvent>, IntakeError> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_match_v1() {
        assert_eq!(MAX_INSTRUCTION_CHARS, 4000);
    }
}
