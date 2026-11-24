//! Slack: Web API client, Socket Mode, intake, Block Kit cards, and the owner notifier.
//!
//! Owner: the Slack engineer (owns every file in `slack/`).
//! `SlackNotifier` here implements `traits::Notifier`. `web::SlackWeb` implements
//! `traits::SlackApi`. The other files are plain functions and types.
//!
//! Files:
//! - `web.rs`: the Web API over reqwest, with the bot, app and owner tokens.
//! - `socket.rs`: the Socket Mode websocket, envelope parsing, acks and reconnects.
//! - `intake.rs`: turning messages into events: owner verification, the mention filter, trust
//!   tiers, conversation keys, DM commands, and the `search.messages` sweep.
//! - `cards.rs`: Block Kit for cards and modals, and parsing taps and submissions.
//!
//! Text rules for everything posted, ported from v1 `src/approvals/blocks.ts` and
//! `src/executor.ts`: escape `&`, `<` and `>` in untrusted text so it cannot produce mentions or
//! links, never unfurl, and replace the em dash with a plain dash.

pub mod cards;
pub mod intake;
pub mod socket;
pub mod web;

use std::cmp::Ordering;
use std::rc::Rc;

use crate::model::{CardView, MessageRef, SubmissionKind};
use crate::traits::{
    ApiError, LocalFuture, Notifier, NotifyError, OutgoingMessage, SlackApi, SlackIdentity,
};

/// Slack cuts a message's `text` beyond this many characters. `tell` stays below it.
pub const MESSAGE_TEXT_LIMIT: usize = 39_000;

/// Posts cards and answers in the owner's DM with the bot.
pub struct SlackNotifier {
    api: Rc<dyn SlackApi>,
    /// The owner's DM channel with the bot, from `conversations.open` at startup.
    owner_dm: String,
}

impl SlackNotifier {
    pub fn new(api: Rc<dyn SlackApi>, owner_dm: String) -> SlackNotifier {
        SlackNotifier { api, owner_dm }
    }

    /// The DM channel cards go to.
    pub fn owner_dm(&self) -> &str {
        &self.owner_dm
    }

    async fn post_card(&self, card: &CardView) -> Result<MessageRef, NotifyError> {
        let message = cards::card_message(card);
        let outgoing = OutgoingMessage {
            channel: self.owner_dm.clone(),
            thread_ts: None,
            text: message.text,
            blocks: Some(message.blocks),
        };
        Ok(self.api.post_message(SlackIdentity::Bot, &outgoing).await?)
    }
}

/// True when an update failed because the old message is gone or cannot be edited, so posting a
/// new card is the right fallback. Auth failures, rate limits and network errors are not: a new
/// post would fail the same way or stack a second card.
fn update_target_gone(err: &ApiError) -> bool {
    match err {
        ApiError::NotFound(_) => true,
        ApiError::Slack(code) => matches!(
            code.as_str(),
            "message_not_found" | "cant_update_message" | "edit_window_closed" | "is_archived"
        ),
        _ => false,
    }
}

impl Notifier for SlackNotifier {
    fn show_card<'a>(
        &'a self,
        card: &'a CardView,
        existing: Option<&'a MessageRef>,
    ) -> LocalFuture<'a, Result<MessageRef, NotifyError>> {
        Box::pin(async move {
            let Some(at) = existing else {
                return self.post_card(card).await;
            };
            let message = cards::card_message(card);
            match self
                .api
                .update_message(at, &message.text, Some(&message.blocks))
                .await
            {
                Ok(()) => Ok(at.clone()),
                // The owner may have deleted the old card. The card still has to reach them.
                Err(err) if update_target_gone(&err) => {
                    tracing::info!(error = %err, "card message is gone, posting a new one");
                    self.post_card(card).await
                }
                Err(err) => Err(err.into()),
            }
        })
    }

    fn open_modal<'a>(
        &'a self,
        trigger_id: &'a str,
        card: &'a CardView,
        kind: SubmissionKind,
    ) -> LocalFuture<'a, Result<(), NotifyError>> {
        Box::pin(async move {
            if kind == SubmissionKind::Edit && !cards::is_editable(card) {
                // A Slack text input holds 3000 characters. Prefilling a cut copy would silently
                // drop the rest on submit.
                return Err(NotifyError::Card(format!(
                    "the text is {} characters long, which is too long to edit in Slack",
                    card.text.chars().count()
                )));
            }
            let view = cards::modal_view(card, kind);
            Ok(self.api.open_view(trigger_id, &view).await?)
        })
    }

    fn tell<'a>(
        &'a self,
        text: &'a str,
        thread_ts: Option<&'a str>,
    ) -> LocalFuture<'a, Result<MessageRef, NotifyError>> {
        Box::pin(async move {
            let outgoing = OutgoingMessage {
                channel: self.owner_dm.clone(),
                thread_ts: thread_ts.filter(|ts| !ts.is_empty()).map(str::to_owned),
                text: plain_text_for_slack(text, MESSAGE_TEXT_LIMIT),
                blocks: None,
            };
            Ok(self.api.post_message(SlackIdentity::Bot, &outgoing).await?)
        })
    }
}

/// Makes untrusted plain text safe to post as a Slack message: em dashes replaced, `&`, `<` and
/// `>` escaped, and cut to at most `max` characters with a note, without splitting an entity.
pub fn plain_text_for_slack(text: &str, max: usize) -> String {
    let clean = replace_em_dash(text);
    let fit = escape_to_fit(&clean, max.saturating_sub(80));
    if fit.truncated {
        format!(
            "{}\n_Truncated. The full text is {} characters long._",
            fit.text,
            clean.chars().count()
        )
    } else {
        fit.text
    }
}

/// Replaces every em dash with a plain dash. Applied to everything standin posts.
pub fn replace_em_dash(text: &str) -> String {
    text.replace('\u{2014}', "-")
}

fn escape_char(ch: char) -> Option<&'static str> {
    match ch {
        '&' => Some("&amp;"),
        '<' => Some("&lt;"),
        '>' => Some("&gt;"),
        _ => None,
    }
}

/// Escapes `&`, `<` and `>`, so untrusted text cannot produce `<!channel>`, `<@U...>` or links.
pub fn escape_mrkdwn(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match escape_char(ch) {
            Some(entity) => out.push_str(entity),
            None => out.push(ch),
        }
    }
    out
}

/// The result of `escape_to_fit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fit {
    /// The escaped text, at most the asked number of characters.
    pub text: String,
    /// How many characters of the input the escaped text covers.
    pub used: usize,
    pub truncated: bool,
}

/// Escapes and cuts so the escaped result is at most `max` characters, without splitting an
/// entity. Slack counts characters, not bytes, so this does too.
pub fn escape_to_fit(raw: &str, max: usize) -> Fit {
    let mut text = String::new();
    let mut len = 0;
    let mut used = 0;
    for ch in raw.chars() {
        let piece_len = escape_char(ch).map_or(1, str::len);
        if len + piece_len > max {
            return Fit {
                text,
                used,
                truncated: true,
            };
        }
        match escape_char(ch) {
            Some(entity) => text.push_str(entity),
            None => text.push(ch),
        }
        len += piece_len;
        used += 1;
    }
    Fit {
        text,
        used,
        truncated: false,
    }
}

/// Turns Slack's escaped text back into plain text: `&lt;` to `<` and so on. Used on text read from
/// Slack before it goes into prompts.
pub fn decode_slack_text(text: &str) -> String {
    // `&amp;` goes last, so "&amp;lt;" becomes "&lt;" and not "<".
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Compares Slack timestamps exactly, without floats, which cannot hold all 16 digits.
pub fn compare_ts(a: &str, b: &str) -> Ordering {
    let (a_sec, a_frac) = a.split_once('.').unwrap_or((a, ""));
    let (b_sec, b_frac) = b.split_once('.').unwrap_or((b, ""));
    let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    if !(digits(a_sec) && digits(a_frac) && digits(b_sec) && digits(b_frac)) {
        // Not a Slack ts. Any stable order will do; well-formedness checks drop these earlier.
        return a.cmp(b);
    }
    let a_sec = a_sec.trim_start_matches('0');
    let b_sec = b_sec.trim_start_matches('0');
    a_sec
        .len()
        .cmp(&b_sec.len())
        .then_with(|| a_sec.cmp(b_sec))
        .then_with(|| {
            let width = a_frac.len().max(b_frac.len());
            let pad = |s: &str| format!("{s:0<width$}");
            pad(a_frac).cmp(&pad(b_frac))
        })
}

#[cfg(test)]
pub(crate) mod fakes {
    //! A fake `SlackApi` shared by the tests in `slack/`.

    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::model::*;
    use crate::traits::*;

    /// Records every call and answers from canned data.
    #[derive(Default)]
    pub struct FakeSlack {
        pub posts: RefCell<Vec<(SlackIdentity, OutgoingMessage)>>,
        pub updates: RefCell<Vec<(MessageRef, String, Option<serde_json::Value>)>>,
        pub views: RefCell<Vec<(String, serde_json::Value)>>,
        pub searches: RefCell<Vec<(String, u32)>>,
        /// Search answers by query prefix ("<@U1>"), as pages.
        pub search_results: RefCell<HashMap<String, Vec<SearchPage>>>,
        pub names: HashMap<String, String>,
        pub channel_names: HashMap<String, String>,
        /// When set, `update_message` fails with this.
        pub update_error: RefCell<Option<ApiError>>,
        /// URLs `socket_url` hands out, in order. Errors are returned as `Auth`.
        pub socket_urls: RefCell<Vec<Result<url::Url, String>>>,
    }

    impl SlackApi for FakeSlack {
        fn auth_test(&self, _: SlackIdentity) -> LocalFuture<'_, Result<SlackAuth, ApiError>> {
            Box::pin(async { Err(ApiError::Decode("not faked".into())) })
        }

        fn open_dm<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async { Ok("D0OWNER".to_owned()) })
        }

        fn post_message<'a>(
            &'a self,
            identity: SlackIdentity,
            message: &'a OutgoingMessage,
        ) -> LocalFuture<'a, Result<MessageRef, ApiError>> {
            Box::pin(async move {
                let mut posts = self.posts.borrow_mut();
                posts.push((identity, message.clone()));
                Ok(MessageRef {
                    channel: message.channel.clone(),
                    ts: format!("1700000000.{:06}", posts.len()),
                })
            })
        }

        fn update_message<'a>(
            &'a self,
            at: &'a MessageRef,
            text: &'a str,
            blocks: Option<&'a serde_json::Value>,
        ) -> LocalFuture<'a, Result<(), ApiError>> {
            Box::pin(async move {
                if let Some(err) = self.update_error.borrow_mut().take() {
                    return Err(err);
                }
                self.updates
                    .borrow_mut()
                    .push((at.clone(), text.to_owned(), blocks.cloned()));
                Ok(())
            })
        }

        fn open_view<'a>(
            &'a self,
            trigger_id: &'a str,
            view: &'a serde_json::Value,
        ) -> LocalFuture<'a, Result<(), ApiError>> {
            Box::pin(async move {
                self.views
                    .borrow_mut()
                    .push((trigger_id.to_owned(), view.clone()));
                Ok(())
            })
        }

        fn search_messages<'a>(
            &'a self,
            query: &'a str,
            page: u32,
        ) -> LocalFuture<'a, Result<SearchPage, ApiError>> {
            Box::pin(async move {
                self.searches.borrow_mut().push((query.to_owned(), page));
                let results = self.search_results.borrow();
                let pages = results
                    .iter()
                    .find(|(prefix, _)| query.starts_with(prefix.as_str()))
                    .map(|(_, pages)| pages.clone())
                    .unwrap_or_default();
                Ok(pages.get(page as usize - 1).cloned().unwrap_or(SearchPage {
                    messages: vec![],
                    page,
                    pages: pages.len() as u32,
                }))
            })
        }

        fn thread<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: u32,
        ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn history<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
            _: u32,
        ) -> LocalFuture<'a, Result<Vec<SlackMessage>, ApiError>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn user_name<'a>(&'a self, user_id: &'a str) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async move {
                self.names
                    .get(user_id)
                    .cloned()
                    .ok_or_else(|| ApiError::NotFound(user_id.to_owned()))
            })
        }

        fn channel_name<'a>(
            &'a self,
            channel: &'a str,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async move {
                self.channel_names
                    .get(channel)
                    .cloned()
                    .ok_or_else(|| ApiError::NotFound(channel.to_owned()))
            })
        }

        fn permalink<'a>(
            &'a self,
            channel: &'a str,
            ts: &'a str,
        ) -> LocalFuture<'a, Result<String, ApiError>> {
            Box::pin(async move {
                Ok(format!(
                    "https://acme.slack.com/archives/{channel}/p{}",
                    ts.replace('.', "")
                ))
            })
        }

        fn socket_url(&self) -> LocalFuture<'_, Result<url::Url, ApiError>> {
            Box::pin(async move {
                let mut urls = self.socket_urls.borrow_mut();
                if urls.is_empty() {
                    return Err(ApiError::Network("no more fake urls".into()));
                }
                urls.remove(0).map_err(ApiError::Auth)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::FakeSlack;
    use super::*;
    use crate::model::{ActionKind, Actor, CardState, Trust};

    #[test]
    fn em_dashes_become_plain_dashes() {
        assert_eq!(replace_em_dash("a \u{2014} b"), "a - b");
    }

    #[test]
    fn escaping_neutralizes_mentions_and_links() {
        assert_eq!(
            escape_mrkdwn("<!channel> & <@U1> <https://x|y>"),
            "&lt;!channel&gt; &amp; &lt;@U1&gt; &lt;https://x|y&gt;"
        );
        assert_eq!(decode_slack_text("&lt;b&gt; &amp;lt;"), "<b> &lt;");
        assert_eq!(decode_slack_text(&escape_mrkdwn("a<&>b")), "a<&>b");
    }

    #[test]
    fn escape_to_fit_never_splits_an_entity() {
        let fit = escape_to_fit("ab&c", 4);
        assert_eq!(fit.text, "ab");
        assert_eq!(fit.used, 2);
        assert!(fit.truncated);
        let fit = escape_to_fit("añb", 3);
        assert_eq!(fit.text, "añb");
        assert!(!fit.truncated);
    }

    #[test]
    fn timestamps_compare_exactly() {
        use std::cmp::Ordering::*;
        assert_eq!(
            compare_ts("1700000000.000100", "1700000000.000099"),
            Greater
        );
        assert_eq!(compare_ts("1700000000.0001", "1700000000.000100"), Equal);
        assert_eq!(compare_ts("999999999.9", "1000000000.0"), Less);
        assert_eq!(compare_ts("1700000000", "1700000000.000001"), Less);
        // Precision a float would lose.
        assert_eq!(compare_ts("1700000000.0000001", "1700000000.0000002"), Less);
    }

    #[test]
    fn long_plain_text_is_cut_with_a_note() {
        let text = "x".repeat(500);
        let out = plain_text_for_slack(&text, 200);
        assert!(out.chars().count() <= 200);
        assert!(out.contains("500 characters"));
        assert_eq!(plain_text_for_slack("a \u{2014} <b>", 200), "a - &lt;b&gt;");
    }

    fn card(text: &str) -> CardView {
        CardView {
            proposal_id: 7,
            version: 2,
            action: ActionKind::SlackReply,
            title: "Reply to Priya".into(),
            destination: "#dev thread".into(),
            destination_url: None,
            requested_by: Actor {
                id: "U2".into(),
                name: "Priya".into(),
                is_bot: false,
            },
            trust: Trust::Other,
            text: text.into(),
            diff_stat: None,
            evidence: vec![],
            questions: vec![],
            confidence: 0.8,
            state: CardState::Pending,
            expires_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cards_post_once_then_update_in_place() {
        let api = Rc::new(FakeSlack::default());
        let notifier = SlackNotifier::new(api.clone(), "D0OWNER".into());
        let posted = notifier.show_card(&card("hello"), None).await.unwrap();
        assert_eq!(posted.channel, "D0OWNER");
        let again = notifier
            .show_card(&card("hello again"), Some(&posted))
            .await
            .unwrap();
        assert_eq!(again, posted);
        assert_eq!(api.posts.borrow().len(), 1);
        assert_eq!(api.updates.borrow().len(), 1);
        assert_eq!(api.posts.borrow()[0].0, SlackIdentity::Bot);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_deleted_card_is_posted_again_but_auth_errors_are_not() {
        let api = Rc::new(FakeSlack::default());
        let notifier = SlackNotifier::new(api.clone(), "D0OWNER".into());
        let old = MessageRef {
            channel: "D0OWNER".into(),
            ts: "1.1".into(),
        };
        *api.update_error.borrow_mut() = Some(ApiError::Slack("message_not_found".into()));
        let new = notifier.show_card(&card("x"), Some(&old)).await.unwrap();
        assert_ne!(new, old);
        assert_eq!(api.posts.borrow().len(), 1);

        *api.update_error.borrow_mut() = Some(ApiError::Auth("invalid_auth".into()));
        assert!(notifier.show_card(&card("x"), Some(&old)).await.is_err());
        assert_eq!(api.posts.borrow().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tell_escapes_and_threads() {
        let api = Rc::new(FakeSlack::default());
        let notifier = SlackNotifier::new(api.clone(), "D0OWNER".into());
        notifier
            .tell("<!channel> done \u{2014} ok", Some("1.2"))
            .await
            .unwrap();
        notifier.tell("plain", Some("")).await.unwrap();
        let posts = api.posts.borrow();
        assert_eq!(posts[0].1.text, "&lt;!channel&gt; done - ok");
        assert_eq!(posts[0].1.thread_ts.as_deref(), Some("1.2"));
        assert_eq!(posts[1].1.thread_ts, None);
        assert!(posts[0].1.blocks.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn modals_open_unless_the_text_is_too_long_to_edit() {
        let api = Rc::new(FakeSlack::default());
        let notifier = SlackNotifier::new(api.clone(), "D0OWNER".into());
        notifier
            .open_modal("trig", &card("short"), SubmissionKind::Edit)
            .await
            .unwrap();
        assert_eq!(api.views.borrow()[0].0, "trig");
        let long = card(&"y".repeat(cards::SLACK_TEXT_LIMIT + 1));
        assert!(matches!(
            notifier
                .open_modal("trig", &long, SubmissionKind::Edit)
                .await,
            Err(NotifyError::Card(_))
        ));
        assert_eq!(api.views.borrow().len(), 1);
    }
}
