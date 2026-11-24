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
//! - The sweep runs `search.messages` for the owner and each group. It looks back
//!   `poll.slack_sweep_lookback_hours`, or further when the last finished sweep is older than
//!   that (after a long sleep), up to `MAX_SWEEP_CATCH_UP_DAYS`. Slack's `after:` works on whole days and leaves out the
//!   named day, so the query starts two days back and results are filtered by ts afterwards.
//!   On the very first sweep, everything found is stored as `Skipped`, so no backlog is worked.
//!
//! Two subtypes are kept as ordinary messages, because a person wrote them and v1's search based
//! poller saw them too: `thread_broadcast` (a thread reply also sent to the channel) and
//! `file_share` (a message with a file attached). Every other subtype is dropped.
//!
//! The sweep never moves the cursor itself. After inserting what `sweep` returned, the caller
//! calls `mark_swept`, so a sweep that failed halfway is simply repeated.

use std::collections::{HashMap, HashSet};

use crate::model::{
    Actor, Conversation, ConversationKey, EventKey, EventPayload, MentionTarget, NewEvent,
    OwnerCommand, OwnerDm, SlackDelivery, SlackMention, SlackMessage, Timestamp, Trust,
};
use crate::traits::{ApiError, SlackApi, Store, StoreError};

use super::{compare_ts, decode_slack_text};

/// Owner DMs longer than this are refused as instructions.
pub const MAX_INSTRUCTION_CHARS: usize = 4000;
/// The cursor key holding the time of the last finished sweep, as a Slack ts.
pub const SWEEP_CURSOR: &str = "slack_sweep_since";
/// Search results per page.
pub const SEARCH_PAGE_SIZE: u32 = 100;
/// Pages read per id. A sweep stops at the first result older than its window, so an ordinary
/// sweep reads one page; the cap only matters when a sweep catches up after days of sleep.
pub const MAX_SEARCH_PAGES: u32 = 10;
/// A sweep never looks back further than this, however long the Mac was asleep.
pub const MAX_SWEEP_CATCH_UP_DAYS: i64 = 7;
/// How far before the last finished sweep a catch-up sweep starts, because Slack's search index
/// can lag a little behind new messages.
const SWEEP_OVERLAP_MINUTES: i64 = 60;
/// Message text longer than this is not something standin handles.
const MAX_TEXT: usize = 40_000;
/// Anything dated further in the future than this did not come from Slack's clock.
const CLOCK_SKEW_SECONDS: i64 = 60;
/// Ids and ts values are short. Longer ones came from a broken or forged payload.
const MAX_ID: usize = 32;

/// Subtypes that a person wrote and that count as ordinary messages.
pub const HUMAN_SUBTYPES: [&str; 2] = ["thread_broadcast", "file_share"];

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

/// True when `text` holds `<@id>` or `<@id|label>`, and not only a longer id that starts the same.
fn has_token(text: &str, prefix: &str, id: &str) -> bool {
    let needle = format!("{prefix}{id}");
    text.match_indices(&needle).any(|(at, _)| {
        matches!(
            text.as_bytes().get(at + needle.len()),
            Some(b'>') | Some(b'|')
        )
    })
}

/// True when the raw text really mentions the user or group, not a word that looks like it.
/// Search returns a group mention as `<@S...>`; the events API writes `<!subteam^S...>`.
pub fn mentions(text: &str, id: &str) -> bool {
    has_token(text, "<@", id) || (id.starts_with('S') && has_token(text, "<!subteam^", id))
}

/// Finds which mention, if any, the raw text makes: the owner first, then the first listed group.
pub fn mention_target(
    text: &str,
    owner_user_id: &str,
    group_ids: &[String],
) -> Option<MentionTarget> {
    if !owner_user_id.is_empty() && mentions(text, owner_user_id) {
        return Some(MentionTarget::Owner);
    }
    group_ids
        .iter()
        .filter(|g| !g.is_empty())
        .find(|g| mentions(text, g))
        .map(|g| MentionTarget::Group(g.clone()))
}

fn is_human_message(message: &SlackMessage) -> bool {
    message.bot_id.is_none()
        && message
            .subtype
            .as_deref()
            .is_none_or(|s| HUMAN_SUBTYPES.contains(&s))
}

/// True when the message's own team, if it carries one, is `team_id`. A person from another
/// workspace in a shared channel carries their own team.
fn same_team(message: &SlackMessage, team_id: &str) -> bool {
    message.team.as_deref().is_none_or(|t| t == team_id)
}

/// The trust tier of a message, from ids only.
pub fn trust_of(message: &SlackMessage, team_id: &str, ctx: &IntakeContext) -> Trust {
    let Some(user) = message.user.as_deref() else {
        return Trust::Other;
    };
    if !is_human_message(message) || user == ctx.bot_user_id || team_id != ctx.owner_team_id {
        return Trust::Other;
    }
    if !same_team(message, &ctx.owner_team_id) {
        return Trust::Other;
    }
    if user == ctx.owner_user_id && message.channel == ctx.owner_dm_channel {
        return Trust::Owner;
    }
    if ctx.trusted.contains(user) {
        return Trust::Trusted;
    }
    Trust::Other
}

/// True when a card tap or modal submission came from the owner, by user id and team id.
pub fn is_owner(user_id: &str, team_id: &str, ctx: &IntakeContext) -> bool {
    user_id == ctx.owner_user_id && team_id == ctx.owner_team_id
}

/// Parses an owner DM command. `None` for any other text, which is an instruction.
pub fn parse_command(text: &str) -> Option<OwnerCommand> {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.to_lowercase().as_str() {
        "pause" => Some(OwnerCommand::Pause),
        "resume" => Some(OwnerCommand::Resume),
        "status" => Some(OwnerCommand::Status),
        "budget" => Some(OwnerCommand::Budget),
        "log" => Some(OwnerCommand::Log),
        "do it" => Some(OwnerCommand::Promote),
        _ => None,
    }
}

fn is_id(value: &str, first: &[u8]) -> bool {
    value.len() >= 2
        && value.len() <= MAX_ID
        && first.contains(&value.as_bytes()[0])
        && value
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// True for `^\d+\.\d+$`, at most 32 characters.
pub fn is_ts(value: &str) -> bool {
    let Some((sec, frac)) = value.split_once('.') else {
        return false;
    };
    value.len() <= MAX_ID
        && !sec.is_empty()
        && !frac.is_empty()
        && sec.bytes().all(|c| c.is_ascii_digit())
        && frac.bytes().all(|c| c.is_ascii_digit())
}

/// True when every field has the shape standin needs. A message that fails is dropped.
pub fn is_well_formed(message: &SlackMessage, now: Timestamp) -> bool {
    let chars = message.text.chars().count();
    let shapes = is_id(&message.channel, b"CDG")
        && is_ts(&message.ts)
        && message.thread_ts.as_deref().is_none_or(is_ts)
        && message.user.as_deref().is_none_or(|u| is_id(u, b"UWB"))
        && (1..=MAX_TEXT).contains(&chars);
    if !shapes {
        return false;
    }
    let latest = now + chrono::Duration::seconds(CLOCK_SKEW_SECONDS);
    ts_to_time(&message.ts).is_some_and(|at| at <= latest)
}

/// The conversation of an owner DM: continues `latest` when its last event was on the same
/// local calendar day as `at`, otherwise starts `dm:<channel>:<ts>`. One conversation, and so one
/// Claude session, per day.
pub fn owner_dm_conversation(
    channel: &str,
    ts: &str,
    at: Timestamp,
    latest: Option<&Conversation>,
) -> ConversationKey {
    owner_dm_conversation_in(channel, ts, at, latest, &chrono::Local)
}

fn owner_dm_conversation_in<Tz: chrono::TimeZone>(
    channel: &str,
    ts: &str,
    at: Timestamp,
    latest: Option<&Conversation>,
    zone: &Tz,
) -> ConversationKey {
    let day = |time: Timestamp| time.with_timezone(zone).date_naive();
    if let Some(conversation) = latest
        && matches!(&conversation.key, ConversationKey::OwnerDm { channel: c, .. } if c == channel)
        && day(conversation.last_event_at) == day(at)
    {
        return conversation.key.clone();
    }
    ConversationKey::OwnerDm {
        channel: channel.to_owned(),
        opened_ts: ts.to_owned(),
    }
}

/// Parses a Slack ts ("1700000000.000100") into a time. `None` for a malformed ts.
pub fn ts_to_time(ts: &str) -> Option<Timestamp> {
    if !is_ts(ts) {
        return None;
    }
    let (sec, frac) = ts.split_once('.')?;
    let seconds: i64 = sec.parse().ok()?;
    // Nanoseconds from the first nine fraction digits.
    let nanos: String = frac.chars().chain(std::iter::repeat('0')).take(9).collect();
    let nanos: u32 = nanos.parse().ok()?;
    chrono::DateTime::from_timestamp(seconds, nanos)
}

/// The ts form of a time, with microseconds, as Slack writes it.
pub fn time_to_ts(at: Timestamp) -> String {
    format!("{}.{:06}", at.timestamp(), at.timestamp_subsec_micros())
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
    let message = &incoming.message;
    if !is_human_message(message) {
        return Ok(Classified::Ignored("bot message or ignored subtype"));
    }
    if message.user.is_none() {
        return Ok(Classified::Ignored("no author"));
    }
    if message.user.as_deref() == Some(ctx.bot_user_id.as_str()) {
        return Ok(Classified::Ignored("standin's own message"));
    }
    if !is_well_formed(message, now) {
        return Ok(Classified::Ignored("malformed message"));
    }
    let Some(occurred_at) = ts_to_time(&message.ts) else {
        return Ok(Classified::Ignored("malformed ts"));
    };
    let trust = trust_of(message, &incoming.team_id, ctx);

    if message.channel == ctx.owner_dm_channel {
        // Only the owner and the bot are in this DM, and only a live socket delivery counts as
        // an instruction.
        if trust != Trust::Owner || incoming.delivery == SlackDelivery::Sweep {
            return Ok(Classified::Ignored(
                "DM to the bot not verified as the owner",
            ));
        }
        let text = decode_slack_text(&message.text).trim().to_owned();
        let chars = text.chars().count();
        if chars > MAX_INSTRUCTION_CHARS {
            return Ok(Classified::TooLong { chars });
        }
        if text.is_empty() {
            return Ok(Classified::Ignored("owner DM without text"));
        }
        let latest = store.latest_owner_dm(&message.channel)?;
        let conversation =
            owner_dm_conversation(&message.channel, &message.ts, occurred_at, latest.as_ref());
        let command = parse_command(&text);
        return Ok(Classified::Event(Box::new(NewEvent {
            key: EventKey::slack(&message.channel, &message.ts),
            conversation,
            trust,
            sender: incoming.author.clone(),
            payload: EventPayload::OwnerDm(OwnerDm {
                channel: message.channel.clone(),
                ts: message.ts.clone(),
                text,
                command,
            }),
            occurred_at,
            received_at: now,
        })));
    }

    if message.user.as_deref() == Some(ctx.owner_user_id.as_str()) {
        return Ok(Classified::Ignored("the owner's own message"));
    }
    if incoming.delivery == SlackDelivery::BotEvent {
        // Someone other than the owner wrote to the bot. standin works only for the owner.
        return Ok(Classified::Ignored("DM to the bot from someone else"));
    }
    let Some(target) = mention_target(&message.text, &ctx.owner_user_id, &ctx.group_ids) else {
        return Ok(Classified::Ignored(
            "no mention of the owner or a listed group",
        ));
    };
    Ok(Classified::Event(Box::new(NewEvent {
        key: EventKey::slack(&message.channel, &message.ts),
        conversation: ConversationKey::SlackThread {
            channel: message.channel.clone(),
            thread_ts: message.thread_root().to_owned(),
        },
        trust,
        sender: incoming.author.clone(),
        payload: EventPayload::SlackMention(SlackMention {
            message: message.clone(),
            channel_name: incoming.channel_name.clone(),
            author: incoming.author.clone(),
            target,
            delivery: incoming.delivery,
        }),
        occurred_at,
        received_at: now,
    })))
}

/// Resolves the author of a message. A failed lookup keeps the id as the name: a missing name
/// only makes a card harder to read.
pub async fn resolve_author(api: &dyn SlackApi, message: &SlackMessage) -> Actor {
    let is_bot = !is_human_message(message);
    let Some(user) = message.user.as_deref() else {
        return Actor {
            id: message.bot_id.clone().unwrap_or_default(),
            name: String::new(),
            is_bot: true,
        };
    };
    let name = match api.user_name(user).await {
        Ok(name) => name,
        Err(err) => {
            tracing::debug!(user, error = %err, "could not resolve a Slack user name");
            user.to_owned()
        }
    };
    Actor {
        id: user.to_owned(),
        name,
        is_bot,
    }
}

/// Resolves the channel name of a message, empty for DMs. A failed lookup gives an empty name.
pub async fn resolve_channel_name(api: &dyn SlackApi, channel: &str) -> String {
    match api.channel_name(channel).await {
        Ok(name) => name,
        Err(err) => {
            tracing::debug!(channel, error = %err, "could not resolve a Slack channel name");
            String::new()
        }
    }
}

/// The `search.messages` query for one id, starting two days before `after`.
pub fn sweep_query(id: &str, after: Timestamp) -> String {
    let day = (after - chrono::Duration::days(2)).format("%Y-%m-%d");
    format!("<@{id}> after:{day}")
}

/// Where a sweep at `now` starts looking. It is `lookback_hours` back, or an hour before the last
/// finished sweep when that is older, so a mention that arrived during a long sleep is still
/// found. It never starts more than `MAX_SWEEP_CATCH_UP_DAYS` back.
pub fn sweep_window_start(
    store: &dyn Store,
    lookback_hours: u32,
    now: Timestamp,
) -> Result<Timestamp, StoreError> {
    let lookback = now - chrono::Duration::hours(i64::from(lookback_hours));
    let floor = now - chrono::Duration::days(MAX_SWEEP_CATCH_UP_DAYS);
    let last = store
        .cursor(SWEEP_CURSOR)?
        .as_deref()
        .and_then(ts_to_time)
        .map(|at| at - chrono::Duration::minutes(SWEEP_OVERLAP_MINUTES));
    let start = match last {
        Some(last) if last < lookback => last,
        _ => lookback,
    };
    Ok(start.max(floor).min(lookback))
}

/// Runs one safety sweep and returns the events found, already classified. The caller inserts
/// them; on the first sweep (no `SWEEP_CURSOR` yet) the caller stores them as `Skipped`.
/// Afterwards the caller calls `mark_swept`.
pub async fn sweep(
    api: &dyn SlackApi,
    store: &dyn Store,
    ctx: &IntakeContext,
    lookback_hours: u32,
    now: Timestamp,
) -> Result<Vec<NewEvent>, IntakeError> {
    let window_start = sweep_window_start(store, lookback_hours, now)?;
    let after_ts = time_to_ts(window_start);

    let mut ids = vec![ctx.owner_user_id.clone()];
    ids.extend(ctx.group_ids.iter().filter(|g| !g.is_empty()).cloned());

    let mut found: HashMap<EventKey, NewEvent> = HashMap::new();
    for id in &ids {
        let query = sweep_query(id, window_start);
        for page in 1..=MAX_SEARCH_PAGES {
            let result = api.search_messages(&query, page).await?;
            let mut reached_old = false;
            for message in result.messages {
                if compare_ts(&message.ts, &after_ts).is_le() {
                    reached_old = true;
                    continue;
                }
                let key = EventKey::slack(&message.channel, &message.ts);
                if found.contains_key(&key) || !mentions(&message.text, id) {
                    continue;
                }
                if message.user.as_deref() == Some(ctx.owner_user_id.as_str()) {
                    continue;
                }
                let incoming = Incoming {
                    author: resolve_author(api, &message).await,
                    channel_name: resolve_channel_name(api, &message.channel).await,
                    // Search ran with the owner's token, so every match is from the owner's team.
                    team_id: ctx.owner_team_id.clone(),
                    delivery: SlackDelivery::Sweep,
                    message,
                };
                match classify(&incoming, ctx, store, now)? {
                    Classified::Event(event) => {
                        found.insert(key, *event);
                    }
                    Classified::TooLong { .. } => {}
                    Classified::Ignored(reason) => {
                        tracing::debug!(reason, "sweep dropped a message");
                    }
                }
            }
            // Results come newest first, so an old one means every later page is old too.
            if reached_old || page >= result.pages {
                break;
            }
        }
    }
    let mut events: Vec<NewEvent> = found.into_values().collect();
    events.sort_by(|a, b| a.occurred_at.cmp(&b.occurred_at).then(a.key.cmp(&b.key)));
    Ok(events)
}

/// True when no sweep has finished yet, so what the next sweep finds is backlog to skip.
pub fn is_first_sweep(store: &dyn Store) -> Result<bool, StoreError> {
    Ok(store.cursor(SWEEP_CURSOR)?.is_none())
}

/// Records a finished sweep: the cursor moves to `now`, the time the sweep ran, and never back.
/// The next sweep starts from here when the gap is longer than the lookback.
pub fn mark_swept(store: &dyn Store, now: Timestamp) -> Result<(), StoreError> {
    let now = time_to_ts(now);
    let current = store.cursor(SWEEP_CURSOR)?.filter(|c| is_ts(c));
    let next = match current {
        Some(c) if compare_ts(&c, &now).is_gt() => c,
        _ => now,
    };
    store.set_cursor(SWEEP_CURSOR, &next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConversationState, Lane};
    use crate::slack::fakes::FakeSlack;
    use crate::traits::SearchPage;

    mod fake_store {
        //! A fake `Store` for the intake tests.

        use std::cell::RefCell;
        use std::collections::HashMap;

        use crate::model::*;
        use crate::traits::*;

        /// A store with only what the Slack code uses: owner DM conversations and cursors.
        #[derive(Default)]
        pub struct FakeStore {
            pub latest_dm: RefCell<Option<Conversation>>,
            pub cursors: RefCell<HashMap<String, String>>,
        }

        const UNUSED: &str = "not used by the slack tests";

        impl Store for FakeStore {
            fn insert_event(
                &self,
                _: NewEvent,
                _: EventStatus,
                _: Timestamp,
            ) -> Result<Option<Event>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn has_event(&self, _: &EventKey) -> Result<bool, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn count_events(&self, _: EventStatus) -> Result<u64, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn claim_next(&self, _: Timestamp) -> Result<Option<WorkItem>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn finish_work(
                &self,
                _: &ConversationKey,
                _: &[RowId],
                _: EventStatus,
                _: Option<&str>,
            ) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn retry_work(
                &self,
                _: &ConversationKey,
                _: &[RowId],
                _: Timestamp,
            ) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn requeue_work(
                &self,
                _: &ConversationKey,
                _: &[RowId],
                _: Timestamp,
            ) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn supersede_pending(
                &self,
                _: &ConversationKey,
                _: uuid::Uuid,
            ) -> Result<u64, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn recover_interrupted(&self, _: Timestamp) -> Result<u64, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn recent_events(
                &self,
                _: &ConversationKey,
                _: usize,
            ) -> Result<Vec<Event>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn conversation(
                &self,
                _: &ConversationKey,
            ) -> Result<Option<Conversation>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn latest_owner_dm(&self, channel: &str) -> Result<Option<Conversation>, StoreError> {
                Ok(self.latest_dm.borrow().clone().filter(
                    |c| matches!(&c.key, ConversationKey::OwnerDm { channel: ch, .. } if ch == channel),
                ))
            }
            fn set_session(
                &self,
                _: &ConversationKey,
                _: Option<&SessionRef>,
            ) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn promote(&self, _: NewEvent, _: Timestamp) -> Result<Option<Event>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn set_card(&self, _: &ConversationKey, _: &MessageRef) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn insert_proposal(&self, _: NewProposal) -> Result<Proposal, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn proposal(&self, _: RowId) -> Result<Option<Proposal>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn transition_proposal(
                &self,
                _: RowId,
                _: ProposalStatus,
                _: ProposalStatus,
                _: Option<&str>,
            ) -> Result<bool, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn set_proposal_text(&self, _: RowId, _: &str) -> Result<bool, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn proposals_with_status(
                &self,
                _: ProposalStatus,
            ) -> Result<Vec<Proposal>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn pending_for(&self, _: &ConversationKey) -> Result<Vec<Proposal>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn expire_proposals(&self, _: Timestamp) -> Result<Vec<Proposal>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn cursor(&self, key: &str) -> Result<Option<String>, StoreError> {
                Ok(self.cursors.borrow().get(key).cloned())
            }
            fn set_cursor(&self, key: &str, value: &str) -> Result<(), StoreError> {
                self.cursors
                    .borrow_mut()
                    .insert(key.to_owned(), value.to_owned());
                Ok(())
            }
            fn cached(&self, _: &str, _: &str) -> Result<Option<String>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn put_cached(&self, _: &str, _: &str, _: &str) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn record_run(&self, _: &RunRecord) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn usage_since(&self, _: Timestamp) -> Result<Usage, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn append_audit(&self, _: &AuditEntry) -> Result<(), StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn recent_audit(&self, _: usize) -> Result<Vec<AuditEntry>, StoreError> {
                unimplemented!("{UNUSED}")
            }
            fn prune_before(&self, _: Timestamp) -> Result<u64, StoreError> {
                unimplemented!("{UNUSED}")
            }
        }
    }
    use fake_store::FakeStore;

    const OWNER: &str = "U0OWNER";
    const GROUP: &str = "S0UI";
    const DM: &str = "D0BOT";

    fn ctx() -> IntakeContext {
        IntakeContext {
            owner_user_id: OWNER.into(),
            owner_team_id: "T1".into(),
            owner_dm_channel: DM.into(),
            bot_user_id: "U0BOT".into(),
            group_ids: vec![GROUP.into()],
            trusted: ["U0PRIYA".to_owned()].into_iter().collect(),
        }
    }

    fn now() -> Timestamp {
        chrono::DateTime::from_timestamp(1_700_000_600, 0).unwrap()
    }

    fn message(channel: &str, ts: &str, user: &str, text: &str) -> SlackMessage {
        SlackMessage {
            channel: channel.into(),
            ts: ts.into(),
            thread_ts: None,
            user: Some(user.into()),
            bot_id: None,
            team: Some("T1".into()),
            subtype: None,
            channel_type: None,
            text: text.into(),
            permalink: None,
        }
    }

    fn incoming(message: SlackMessage, delivery: SlackDelivery) -> Incoming {
        Incoming {
            author: Actor {
                id: message.user.clone().unwrap_or_default(),
                name: "Someone".into(),
                is_bot: false,
            },
            message,
            delivery,
            team_id: "T1".into(),
            channel_name: "#dev".into(),
        }
    }

    fn classify_one(m: SlackMessage, delivery: SlackDelivery) -> Classified {
        classify(&incoming(m, delivery), &ctx(), &FakeStore::default(), now()).unwrap()
    }

    #[test]
    fn limits_match_v1() {
        assert_eq!(MAX_INSTRUCTION_CHARS, 4000);
    }

    #[test]
    fn mentions_tell_real_tokens_from_look_alikes() {
        assert!(mentions(&format!("hi <@{OWNER}>"), OWNER));
        assert!(mentions(&format!("hi <@{OWNER}|apurv>"), OWNER));
        assert!(mentions(&format!("cc <!subteam^{GROUP}|@ui>"), GROUP));
        assert!(mentions(&format!("<@{GROUP}> heads up"), GROUP));
        assert!(!mentions(&format!("the word {OWNER}"), OWNER));
        assert!(!mentions(&format!("<@{OWNER}2>"), OWNER));
        assert!(!mentions(&format!("<@{OWNER}>"), GROUP));
        assert!(!mentions(&format!("<!subteam^{OWNER}>"), OWNER));
    }

    #[test]
    fn the_owner_wins_over_groups() {
        let groups = vec!["S1".to_owned(), "S2".to_owned()];
        assert_eq!(
            mention_target("<!subteam^S2> <@U1>", "U1", &groups),
            Some(MentionTarget::Owner)
        );
        assert_eq!(
            mention_target("<@S2> and <@S1>", "U1", &groups),
            Some(MentionTarget::Group("S1".into()))
        );
        assert_eq!(mention_target("nothing", "U1", &groups), None);
    }

    #[test]
    fn trust_comes_from_ids_only() {
        let c = ctx();
        let owner_dm = message(DM, "1700000000.000100", OWNER, "do it");
        assert_eq!(trust_of(&owner_dm, "T1", &c), Trust::Owner);
        // Wrong team in the envelope or on the message.
        assert_eq!(trust_of(&owner_dm, "T2", &c), Trust::Other);
        let mut foreign = owner_dm.clone();
        foreign.team = Some("T2".into());
        assert_eq!(trust_of(&foreign, "T1", &c), Trust::Other);
        // The owner outside the DM is not giving instructions.
        let elsewhere = message("C1", "1700000000.000100", OWNER, "x");
        assert_eq!(trust_of(&elsewhere, "T1", &c), Trust::Other);
        // Bots, subtypes and missing users.
        let mut bot = owner_dm.clone();
        bot.bot_id = Some("B1".into());
        assert_eq!(trust_of(&bot, "T1", &c), Trust::Other);
        let mut edited = owner_dm.clone();
        edited.subtype = Some("message_changed".into());
        assert_eq!(trust_of(&edited, "T1", &c), Trust::Other);
        let mut broadcast = owner_dm.clone();
        broadcast.subtype = Some("thread_broadcast".into());
        assert_eq!(trust_of(&broadcast, "T1", &c), Trust::Owner);
        let mut nobody = owner_dm;
        nobody.user = None;
        assert_eq!(trust_of(&nobody, "T1", &c), Trust::Other);
        // Listed people.
        let priya = message("C1", "1700000000.000100", "U0PRIYA", "x");
        assert_eq!(trust_of(&priya, "T1", &c), Trust::Trusted);
        assert!(is_owner(OWNER, "T1", &c));
        assert!(!is_owner(OWNER, "T2", &c));
    }

    #[test]
    fn commands_ignore_case_and_space() {
        assert_eq!(parse_command("  Pause \n"), Some(OwnerCommand::Pause));
        assert_eq!(parse_command("DO   it"), Some(OwnerCommand::Promote));
        assert_eq!(parse_command("budget"), Some(OwnerCommand::Budget));
        assert_eq!(parse_command("log"), Some(OwnerCommand::Log));
        assert_eq!(parse_command("pause the deploy"), None);
        assert_eq!(parse_command("status?"), None);
    }

    #[test]
    fn shapes_are_checked() {
        let good = message("C1", "1700000000.000100", "U1", "hi");
        assert!(is_well_formed(&good, now()));
        for bad in [
            SlackMessage {
                channel: "X1".into(),
                ..good.clone()
            },
            SlackMessage {
                channel: "c1".into(),
                ..good.clone()
            },
            SlackMessage {
                ts: "1700000000".into(),
                ..good.clone()
            },
            SlackMessage {
                ts: "17e8.1".into(),
                ..good.clone()
            },
            SlackMessage {
                thread_ts: Some("x".into()),
                ..good.clone()
            },
            SlackMessage {
                text: String::new(),
                ..good.clone()
            },
            SlackMessage {
                text: "a".repeat(40_001),
                ..good.clone()
            },
            // More than a minute in the future.
            SlackMessage {
                ts: "1700000700.000000".into(),
                ..good.clone()
            },
        ] {
            assert!(!is_well_formed(&bad, now()), "{bad:?}");
        }
    }

    #[test]
    fn ts_parse_and_format() {
        let at = ts_to_time("1700000000.000100").unwrap();
        assert_eq!(at.timestamp(), 1_700_000_000);
        assert_eq!(at.timestamp_subsec_micros(), 100);
        assert_eq!(time_to_ts(at), "1700000000.000100");
        assert_eq!(ts_to_time("abc"), None);
        assert_eq!(ts_to_time("99999999999999999999.1"), None);
    }

    fn dm_conversation(opened: &str, last: Timestamp) -> Conversation {
        Conversation {
            key: ConversationKey::OwnerDm {
                channel: DM.into(),
                opened_ts: opened.into(),
            },
            lane: Lane::Owner,
            top_trust: Trust::Owner,
            promoted: false,
            state: ConversationState::Idle,
            due_at: None,
            session: None,
            card: None,
            last_event_at: last,
            created_at: last,
        }
    }

    #[test]
    fn owner_dms_start_a_new_conversation_each_local_day() {
        // 2026-11-24 09:00 in India is 03:30 UTC.
        let india = chrono::FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        let last = chrono::DateTime::parse_from_rfc3339("2026-11-24T09:00:00+05:30")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let conv = dm_conversation("1795500000.000000", last);
        // Late the same evening, local time, even after hours of silence.
        let evening = last + chrono::Duration::hours(14) + chrono::Duration::minutes(59);
        assert_eq!(
            owner_dm_conversation_in(DM, "1.1", evening, Some(&conv), &india),
            conv.key
        );
        // Past local midnight, though only fifteen hours later.
        let next_day = last + chrono::Duration::hours(15);
        assert_eq!(
            owner_dm_conversation_in(DM, "1795554000.000000", next_day, Some(&conv), &india),
            ConversationKey::OwnerDm {
                channel: DM.into(),
                opened_ts: "1795554000.000000".into()
            }
        );
        assert!(matches!(
            owner_dm_conversation_in("D0OTHER", "1.1", evening, Some(&conv), &india),
            ConversationKey::OwnerDm { channel, .. } if channel == "D0OTHER"
        ));
    }

    #[test]
    fn owner_dms_become_instructions_or_commands() {
        let store = FakeStore::default();
        *store.latest_dm.borrow_mut() = Some(dm_conversation("1700000000.000000", now()));
        let m = message(DM, "1700000500.000100", OWNER, "  review &lt;this&gt; ");
        let got = classify(&incoming(m, SlackDelivery::BotEvent), &ctx(), &store, now()).unwrap();
        let Classified::Event(event) = got else {
            panic!("{got:?}")
        };
        assert_eq!(event.trust, Trust::Owner);
        assert_eq!(event.key, EventKey::slack(DM, "1700000500.000100"));
        assert_eq!(
            event.conversation,
            ConversationKey::OwnerDm {
                channel: DM.into(),
                opened_ts: "1700000000.000000".into()
            }
        );
        let EventPayload::OwnerDm(dm) = &event.payload else {
            panic!()
        };
        assert_eq!(dm.text, "review <this>");
        assert_eq!(dm.command, None);

        let m = message(DM, "1700000500.000200", OWNER, "STATUS");
        let Classified::Event(event) = classify_one(m, SlackDelivery::UserEvent) else {
            panic!()
        };
        let EventPayload::OwnerDm(dm) = &event.payload else {
            panic!()
        };
        assert_eq!(dm.command, Some(OwnerCommand::Status));
    }

    #[test]
    fn unverified_or_long_dms_are_not_instructions() {
        let long = message(DM, "1700000500.000100", OWNER, &"a".repeat(4001));
        assert_eq!(
            classify_one(long, SlackDelivery::BotEvent),
            Classified::TooLong { chars: 4001 }
        );
        let stranger = message(DM, "1700000500.000100", "U0EVE", "pause");
        assert!(matches!(
            classify_one(stranger, SlackDelivery::BotEvent),
            Classified::Ignored(_)
        ));
        let mut wrong_team = incoming(
            message(DM, "1700000500.000100", OWNER, "pause"),
            SlackDelivery::BotEvent,
        );
        wrong_team.team_id = "T2".into();
        assert!(matches!(
            classify(&wrong_team, &ctx(), &FakeStore::default(), now()).unwrap(),
            Classified::Ignored(_)
        ));
        let swept = message(DM, "1700000500.000100", OWNER, "pause");
        assert!(matches!(
            classify_one(swept, SlackDelivery::Sweep),
            Classified::Ignored(_)
        ));
        // Someone else's DM to the bot, even with a mention.
        let other_dm = message(
            "D0EVE",
            "1700000500.000100",
            "U0EVE",
            &format!("<@{OWNER}>"),
        );
        assert!(matches!(
            classify_one(other_dm, SlackDelivery::BotEvent),
            Classified::Ignored(_)
        ));
    }

    #[test]
    fn mentions_become_thread_events() {
        let mut m = message(
            "C0DEV",
            "1700000500.000100",
            "U0PRIYA",
            &format!("<!subteam^{GROUP}> <@{OWNER}> can you look?"),
        );
        m.thread_ts = Some("1700000400.000100".into());
        let Classified::Event(event) = classify_one(m, SlackDelivery::UserEvent) else {
            panic!()
        };
        assert_eq!(event.trust, Trust::Trusted);
        assert_eq!(
            event.conversation,
            ConversationKey::SlackThread {
                channel: "C0DEV".into(),
                thread_ts: "1700000400.000100".into()
            }
        );
        let EventPayload::SlackMention(mention) = &event.payload else {
            panic!()
        };
        assert_eq!(mention.target, MentionTarget::Owner);
        assert_eq!(mention.channel_name, "#dev");
        assert_eq!(mention.delivery, SlackDelivery::UserEvent);
    }

    #[test]
    fn noise_is_dropped() {
        let plain = message("C0DEV", "1700000500.000100", "U0EVE", "no mention here");
        let own = message("C0DEV", "1700000500.000100", OWNER, &format!("<@{OWNER}>"));
        let bot_self = message(
            "C0DEV",
            "1700000500.000100",
            "U0BOT",
            &format!("<@{OWNER}>"),
        );
        let mut edit = message(
            "C0DEV",
            "1700000500.000100",
            "U0EVE",
            &format!("<@{OWNER}>"),
        );
        edit.subtype = Some("message_changed".into());
        let mut bot = message(
            "C0DEV",
            "1700000500.000100",
            "U0EVE",
            &format!("<@{OWNER}>"),
        );
        bot.bot_id = Some("B1".into());
        for m in [plain, own, bot_self, edit, bot] {
            assert!(
                matches!(
                    classify_one(m.clone(), SlackDelivery::UserEvent),
                    Classified::Ignored(_)
                ),
                "{m:?}"
            );
        }
    }

    #[test]
    fn sweep_queries_start_two_days_back() {
        let after = ts_to_time("1700000000.000100").unwrap();
        assert_eq!(
            sweep_query(OWNER, after),
            format!("<@{OWNER}> after:2023-11-12")
        );
    }

    fn found(ts: &str, user: &str, text: &str) -> SlackMessage {
        let mut m = message("C0DEV", ts, user, text);
        m.team = None;
        m.permalink = Some(format!(
            "https://acme.slack.com/archives/C0DEV/p{}",
            ts.replace('.', "")
        ));
        m
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sweep_finds_each_mention_once_oldest_first() {
        let mut api = FakeSlack::default();
        api.names.insert("U0PRIYA".into(), "Priya".into());
        api.channel_names.insert("C0DEV".into(), "#dev".into());
        let now = now();
        // The lookback is one hour: anything at or before now - 1h is old.
        api.search_results.borrow_mut().insert(
            format!("<@{OWNER}>"),
            vec![SearchPage {
                messages: vec![
                    found("1700000500.000100", "U0PRIYA", &format!("<@{OWNER}> look")),
                    found("1700000400.000100", OWNER, &format!("<@{OWNER}> me")),
                    found("1700000300.000100", "U0PRIYA", &format!("about {OWNER}")),
                    found("1699996000.000100", "U0PRIYA", &format!("<@{OWNER}> old")),
                ],
                page: 1,
                pages: 3,
            }],
        );
        api.search_results.borrow_mut().insert(
            format!("<@{GROUP}>"),
            vec![SearchPage {
                messages: vec![
                    found(
                        "1700000500.000100",
                        "U0PRIYA",
                        &format!("<@{GROUP}> <@{OWNER}> look"),
                    ),
                    found(
                        "1700000200.000100",
                        "U0RAVI",
                        &format!("<@{GROUP}> heads up"),
                    ),
                ],
                page: 1,
                pages: 1,
            }],
        );
        let store = FakeStore::default();
        let events = sweep(&api, &store, &ctx(), 1, now).await.unwrap();
        let keys: Vec<_> = events.iter().map(|e| e.key.0.clone()).collect();
        assert_eq!(
            keys,
            [
                "slack:C0DEV:1700000200.000100",
                "slack:C0DEV:1700000500.000100"
            ]
        );
        assert_eq!(events[1].sender.name, "Priya");
        // A failed name lookup keeps the id.
        assert_eq!(events[0].sender.name, "U0RAVI");
        let EventPayload::SlackMention(m) = &events[0].payload else {
            panic!()
        };
        assert_eq!(m.delivery, SlackDelivery::Sweep);
        assert_eq!(m.target, MentionTarget::Group(GROUP.into()));
        // The owner's search stopped at the first old result instead of reading page 2.
        let searches = api.searches.borrow();
        assert_eq!(searches.len(), 2);
        assert!(searches[0].0.ends_with("after:2023-11-12"));

        assert!(is_first_sweep(&store).unwrap());
        mark_swept(&store, now).unwrap();
        assert!(!is_first_sweep(&store).unwrap());
        assert_eq!(
            store.cursor(SWEEP_CURSOR).unwrap().as_deref(),
            Some("1700000600.000000")
        );
        // The cursor never moves back.
        mark_swept(&store, now - chrono::Duration::hours(1)).unwrap();
        assert_eq!(
            store.cursor(SWEEP_CURSOR).unwrap().as_deref(),
            Some("1700000600.000000")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_sweep_after_a_long_sleep_reaches_back_to_the_last_sweep() {
        let mut api = FakeSlack::default();
        api.names.insert("U0PRIYA".into(), "Priya".into());
        let now = now();
        let hours = |h: i64| now - chrono::Duration::hours(h);
        // The last sweep ran 63 hours ago, before the lid closed for the weekend.
        let store = FakeStore::default();
        mark_swept(&store, hours(63)).unwrap();
        let friday = time_to_ts(hours(62));
        let too_old = time_to_ts(hours(70));
        api.search_results.borrow_mut().insert(
            format!("<@{OWNER}>"),
            vec![SearchPage {
                messages: vec![
                    found(&friday, "U0PRIYA", &format!("<@{OWNER}> look")),
                    found(&too_old, "U0PRIYA", &format!("<@{OWNER}> old")),
                ],
                page: 1,
                pages: 1,
            }],
        );
        let ctx = IntakeContext {
            group_ids: Vec::new(),
            ..ctx()
        };
        let events = sweep(&api, &store, &ctx, 24, now).await.unwrap();
        let keys: Vec<_> = events.iter().map(|e| e.key.0.clone()).collect();
        assert_eq!(keys, [format!("slack:C0DEV:{friday}")]);

        // A sweep never reaches back further than a week.
        let ancient = FakeStore::default();
        mark_swept(&ancient, now - chrono::Duration::days(30)).unwrap();
        assert_eq!(
            sweep_window_start(&ancient, 24, now).unwrap(),
            now - chrono::Duration::days(MAX_SWEEP_CATCH_UP_DAYS)
        );
        // A recent sweep keeps the ordinary lookback.
        let recent = FakeStore::default();
        mark_swept(&recent, hours(1)).unwrap();
        assert_eq!(sweep_window_start(&recent, 24, now).unwrap(), hours(24));
    }

    #[test]
    fn an_empty_first_sweep_still_counts() {
        let store = FakeStore::default();
        mark_swept(&store, now()).unwrap();
        assert_eq!(
            store.cursor(SWEEP_CURSOR).unwrap().as_deref(),
            Some("1700000600.000000")
        );
    }
}
