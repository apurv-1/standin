//! Block Kit cards and modals, and parsing taps and submissions.
//!
//! Owner: the Slack engineer.
//! Implements no trait. Pure functions over `model::CardView`, used by `SlackNotifier` and
//! `socket.rs`.
//!
//! Card layout, ported from v1 `src/approvals/blocks.ts` and extended for v2:
//! - header: the action label and title (plain text, at most 150 characters),
//! - context: who asked, their tier, and the destination with a safe link,
//! - the exact final text in sections, escaped and cut to Slack's 3000 character section limit,
//!   with a truncation note; code fences are broken with a zero width space,
//! - the diff stat in a code block for push actions,
//! - open questions, then evidence with links, one line per claim,
//! - confidence and expiry in a context line,
//! - actions: Approve (primary), Edit, Reject (danger), and Answer when there are questions.
//!   Only `CardState::Pending` shows buttons; other states show a one-line status instead.
//! - Every mrkdwn object sets `verbatim: true`.
//! - A button's `value` is `<proposal id>:<version>`, so a tap on an old version is detected.
//!
//! As in v1, a text too long to show in full on the card cannot be approved from Slack: the card
//! then shows its start, says so, and offers only Reject (and Answer when there are questions).

use serde_json::{Value, json};

use super::{escape_mrkdwn, escape_to_fit, replace_em_dash};
use crate::model::{
    ActionKind, CardAction, CardButton, CardState, CardSubmission, CardView, SubmissionKind, Trust,
};

pub const APPROVE_ACTION: &str = "standin_approve";
pub const EDIT_ACTION: &str = "standin_edit";
pub const REJECT_ACTION: &str = "standin_reject";
pub const ANSWER_ACTION: &str = "standin_answer";
pub const EDIT_CALLBACK: &str = "standin_edit_modal";
pub const ANSWER_CALLBACK: &str = "standin_answer_modal";
pub const MODAL_BLOCK: &str = "standin_text";
pub const MODAL_INPUT: &str = "standin_text_input";

/// Slack rejects a section, or a modal text input value, longer than this.
pub const SLACK_TEXT_LIMIT: usize = 3000;
/// Slack rejects a header longer than this.
pub const HEADER_LIMIT: usize = 150;
/// Slack allows at most this many blocks in a message.
pub const MAX_BLOCKS: usize = 50;

/// Room kept free in a section for the code fences and the truncation note.
const SECTION_OVERHEAD: usize = 120;
/// A 4000 character reply needs at most 7 sections even when every character is escaped. The
/// other blocks of a card stay far below the rest of Slack's 50 block limit.
const MAX_BODY_SECTIONS: usize = 10;
/// At most this many evidence lines are shown. The rest are counted.
const MAX_EVIDENCE: usize = 10;
/// Status details (results and errors) are cut to this many characters.
const MAX_STATUS_DETAIL: usize = 500;
/// Slack modal titles are limited to 24 characters.
const MODAL_TITLE_LIMIT: usize = 24;

#[derive(Debug, thiserror::Error)]
pub enum CardError {
    #[error("payload has an unexpected shape: {0}")]
    Shape(String),
    #[error("unknown action id {0}")]
    UnknownAction(String),
}

/// The full message for a card: fallback text and blocks.
#[derive(Debug, Clone, PartialEq)]
pub struct CardMessage {
    pub text: String,
    pub blocks: serde_json::Value,
}

fn mrkdwn(text: impl Into<String>) -> Value {
    json!({ "type": "mrkdwn", "text": text.into(), "verbatim": true })
}

fn plain(text: impl Into<String>) -> Value {
    json!({ "type": "plain_text", "text": text.into(), "emoji": false })
}

fn section(text: impl Into<String>) -> Value {
    json!({ "type": "section", "text": mrkdwn(text) })
}

fn context(text: impl Into<String>) -> Value {
    json!({ "type": "context", "elements": [mrkdwn(text)] })
}

fn truncation_note(total: usize) -> String {
    format!("\n_Truncated. The full text is {total} characters long._")
}

/// Cuts to at most `max` characters, ending with "..." when cut.
fn cut_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}...")
}

/// Collapses whitespace so a value fits on one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Trims, and breaks up triple backticks with a zero width space, because they would close the
/// code block early.
fn fence_safe(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut run = 0;
    for ch in trimmed.chars() {
        if ch == '`' {
            run += 1;
            if run == 3 {
                out.push('\u{200b}');
                run = 1;
            }
        } else {
            run = 0;
        }
        out.push(ch);
    }
    out
}

/// A section that shows untrusted text verbatim in a code block, cut with a note when too long.
fn code_section(raw: &str) -> Value {
    let safe = fence_safe(raw);
    if safe.is_empty() {
        return section("_(empty)_");
    }
    let fit = escape_to_fit(&safe, SLACK_TEXT_LIMIT - SECTION_OVERHEAD);
    let note = if fit.truncated {
        truncation_note(raw.trim().chars().count())
    } else {
        String::new()
    };
    section(format!("```\n{}\n```{note}", fit.text))
}

/// Sections that together show all of an untrusted text verbatim, each in its own code block.
/// `None` when the text needs more than `max_sections` sections.
fn code_sections(raw: &str, max_sections: usize) -> Option<Vec<Value>> {
    let safe = fence_safe(raw);
    if safe.is_empty() {
        return Some(vec![code_section(raw)]);
    }
    let mut rest: &str = &safe;
    let mut blocks = Vec::new();
    while !rest.is_empty() {
        if blocks.len() == max_sections {
            return None;
        }
        let fit = escape_to_fit(rest, SLACK_TEXT_LIMIT - SECTION_OVERHEAD);
        blocks.push(section(format!("```\n{}\n```", fit.text)));
        let cut = rest
            .char_indices()
            .nth(fit.used)
            .map_or(rest.len(), |(i, _)| i);
        rest = &rest[cut..];
    }
    Some(blocks)
}

/// All of an untrusted text in code blocks, or its start with `complete` false when it is too long
/// to show in full.
fn full_text(raw: &str) -> (Vec<Value>, bool) {
    match code_sections(raw, MAX_BODY_SECTIONS) {
        Some(blocks) => (blocks, true),
        None => (vec![code_section(raw)], false),
    }
}

/// A Slack link for an http(s) URL, or `None`. Characters that would end the link early are
/// encoded. `label` must already be escaped.
pub fn safe_link(raw: &str, label: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return None;
    }
    let mut href = String::with_capacity(parsed.as_str().len());
    for ch in parsed.as_str().chars() {
        match ch {
            '&' => href.push_str("&amp;"),
            '<' => href.push_str("%3C"),
            '>' => href.push_str("%3E"),
            '|' => href.push_str("%7C"),
            _ => href.push(ch),
        }
    }
    if href.len() > 2000 {
        return None;
    }
    let label = label.replace(['|', '>'], "");
    Some(format!("<{href}|{label}>"))
}

fn trust_label(trust: Trust) -> &'static str {
    match trust {
        Trust::Owner => "you",
        Trust::Trusted => "trusted",
        Trust::Other => "not trusted",
    }
}

/// A short human label for an action kind, for headers and the audit log.
pub fn action_label(action: ActionKind) -> &'static str {
    match action {
        ActionKind::DmOwner => "Answer you in this DM",
        ActionKind::SlackReply => "Reply in Slack as you",
        ActionKind::SlackPost => "Post in Slack as you",
        ActionKind::GitlabNote => "Post GitLab comment",
        ActionKind::MrApprove => "Approve merge request",
        ActionKind::PushStandinBranch => "Push standin branch",
        ActionKind::PushReviewBranch => "Push to review branch",
        ActionKind::MrOpen => "Open merge request",
        ActionKind::MrMerge => "Merge merge request",
        ActionKind::Delete => "Delete",
        ActionKind::ForcePush => "Force-push",
        ActionKind::ChangeSettings => "Change settings",
    }
}

fn header_text(card: &CardView) -> String {
    let title = one_line(&card.title);
    let title = if title.is_empty() {
        "Untitled proposal"
    } else {
        &title
    };
    cut_chars(
        &format!("{}: {title}", action_label(card.action)),
        HEADER_LIMIT,
    )
}

fn who_and_where(card: &CardView) -> String {
    let who = if card.requested_by.name.trim().is_empty() {
        &card.requested_by.id
    } else {
        &card.requested_by.name
    };
    let who = escape_mrkdwn(&cut_chars(&one_line(who), 80));
    let destination = escape_mrkdwn(&cut_chars(&one_line(&card.destination), 200));
    let destination = card
        .destination_url
        .as_deref()
        .and_then(|url| safe_link(url, &destination))
        .unwrap_or(destination);
    let mut line = format!(
        "Asked by *{who}* ({})  |  To: {destination}",
        trust_label(card.trust)
    );
    if card.requested_by.is_bot {
        line.push_str("  |  _sent by a bot_");
    }
    line
}

/// Bullet lines of escaped text, together cut to fit one section.
fn bullet_section(title: &str, lines: &[String]) -> Value {
    let body = lines
        .iter()
        .map(|line| format!("\u{2022} {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    // The lines are already escaped, so cut by characters without escaping again.
    let body = cut_chars(&body, SLACK_TEXT_LIMIT - SECTION_OVERHEAD);
    section(format!("*{title}*\n{body}"))
}

fn questions_block(card: &CardView) -> Option<Value> {
    let lines: Vec<String> = card
        .questions
        .iter()
        .map(|q| one_line(q))
        .filter(|q| !q.is_empty())
        .map(|q| escape_mrkdwn(&cut_chars(&q, 500)))
        .collect();
    (!lines.is_empty()).then(|| bullet_section("Open questions", &lines))
}

fn evidence_block(card: &CardView) -> Option<Value> {
    let mut lines: Vec<String> = card
        .evidence
        .iter()
        .take(MAX_EVIDENCE)
        .map(|e| {
            let claim = escape_mrkdwn(&cut_chars(&one_line(&e.claim), 300));
            let mut line = if claim.is_empty() {
                "_(no claim)_".to_owned()
            } else {
                claim
            };
            if let Some(link) = e.url.as_deref().and_then(|u| safe_link(u, "source")) {
                line.push_str(&format!(" ({link})"));
            }
            if let Some(id) = e.call_id {
                line.push_str(&format!(" _[read #{id}]_"));
            }
            line
        })
        .collect();
    if card.evidence.len() > MAX_EVIDENCE {
        lines.push(format!("_and {} more_", card.evidence.len() - MAX_EVIDENCE));
    }
    (!lines.is_empty()).then(|| bullet_section("Evidence", &lines))
}

fn footer(card: &CardView) -> Value {
    let confidence = if card.confidence.is_finite() {
        (card.confidence.clamp(0.0, 1.0) * 100.0).round() as u32
    } else {
        0
    };
    let epoch = card.expires_at.timestamp();
    let fallback = card.expires_at.format("%Y-%m-%d %H:%M UTC");
    context(format!(
        "Confidence {confidence}%  |  Expires <!date^{epoch}^{{date_short_pretty}} at {{time}}|{fallback}>  |  Card #{}, version {}",
        card.proposal_id, card.version
    ))
}

/// What the card shows of the action itself. `complete` is false when the text is too long to
/// show in full, so the owner must not approve it from Slack.
fn preview(card: &CardView) -> (Vec<Value>, bool) {
    let text = replace_em_dash(&card.text);
    let mut blocks = Vec::new();
    let mut complete = true;
    if !text.trim().is_empty() {
        let (body, all) = full_text(&text);
        blocks.extend(body);
        complete = all;
    } else if card.action == ActionKind::MrApprove {
        blocks.push(section("Approves the merge request at its current head."));
    }
    if let Some(stat) = card.diff_stat.as_deref().filter(|s| !s.trim().is_empty()) {
        blocks.push(code_section(stat));
    }
    if !complete {
        blocks.push(section(
            "_This text is too long to show in full here, so it cannot be approved from Slack. Reject it, or post it yourself._",
        ));
    }
    (blocks, complete)
}

/// True when the Edit modal can hold the card's text without cutting it.
pub fn is_editable(card: &CardView) -> bool {
    !card.text.trim().is_empty() && card.text.chars().count() <= SLACK_TEXT_LIMIT
}

fn button(action_id: &str, label: &str, value: &str, style: Option<&str>) -> Value {
    let mut b = json!({
        "type": "button",
        "action_id": action_id,
        "text": plain(label),
        "value": value,
    });
    if let Some(style) = style {
        b["style"] = json!(style);
    }
    b
}

fn buttons(card: &CardView, complete: bool) -> Value {
    let value = format!("{}:{}", card.proposal_id, card.version);
    let mut elements = Vec::new();
    if complete {
        elements.push(button(APPROVE_ACTION, "Approve", &value, Some("primary")));
        if is_editable(card) {
            elements.push(button(EDIT_ACTION, "Edit", &value, None));
        }
    }
    elements.push(button(REJECT_ACTION, "Reject", &value, Some("danger")));
    if !card.questions.is_empty() {
        elements.push(button(ANSWER_ACTION, "Answer", &value, None));
    }
    json!({ "type": "actions", "elements": elements })
}

fn status_label(state: &CardState) -> &'static str {
    match state {
        CardState::Pending => "Waiting for you",
        CardState::Working => "Working on it",
        CardState::Done(_) => "Done",
        CardState::Failed(_) => "Failed",
        CardState::Rejected => "Rejected",
        CardState::Expired => "Expired",
        CardState::Withdrawn => "Withdrawn",
        CardState::Refused(_) => "Refused by policy",
        CardState::Revising => "Preparing a new version",
    }
}

fn status_block(state: &CardState) -> Value {
    let detail = match state {
        CardState::Done(d) | CardState::Failed(d) | CardState::Refused(d) => {
            let d = one_line(d);
            (!d.is_empty()).then(|| escape_mrkdwn(&cut_chars(&d, MAX_STATUS_DETAIL)))
        }
        _ => None,
    };
    match detail {
        Some(detail) => section(format!("*{}:* {detail}", status_label(state))),
        None => section(format!("*{}*", status_label(state))),
    }
}

/// Replaces every em dash in every string of a JSON value.
fn scrub_em_dashes(value: &mut Value) {
    match value {
        Value::String(s) if s.contains('\u{2014}') => *s = replace_em_dash(s),
        Value::Array(items) => items.iter_mut().for_each(scrub_em_dashes),
        Value::Object(map) => map.values_mut().for_each(scrub_em_dashes),
        _ => {}
    }
}

/// Builds the card message.
pub fn card_message(card: &CardView) -> CardMessage {
    let header = header_text(card);
    let mut blocks = vec![
        json!({ "type": "header", "text": plain(header.clone()) }),
        context(who_and_where(card)),
    ];
    let (preview, complete) = preview(card);
    blocks.extend(preview);
    blocks.extend(questions_block(card));
    blocks.extend(evidence_block(card));
    blocks.push(footer(card));
    let last = if card.state == CardState::Pending {
        buttons(card, complete)
    } else {
        status_block(&card.state)
    };
    // Never more than Slack's limit. The body is capped well below it, so this only guards.
    blocks.truncate(MAX_BLOCKS - 1);
    blocks.push(last);

    let text = match card.state {
        CardState::Pending => format!("Approval needed: {}", escape_mrkdwn(&header)),
        ref other => format!("{}: {}", status_label(other), escape_mrkdwn(&header)),
    };
    let mut blocks = Value::Array(blocks);
    scrub_em_dashes(&mut blocks);
    CardMessage {
        text: replace_em_dash(&text),
        blocks,
    }
}

/// Builds the Edit modal (prefilled with the card text) or the Answer modal (with the questions).
/// `private_metadata` carries `<proposal id>:<version>`.
pub fn modal_view(card: &CardView, kind: SubmissionKind) -> serde_json::Value {
    let metadata = format!("{}:{}", card.proposal_id, card.version);
    let mut view = match kind {
        SubmissionKind::Edit => {
            let initial: String = replace_em_dash(&card.text)
                .chars()
                .take(SLACK_TEXT_LIMIT)
                .collect();
            json!({
                "type": "modal",
                "callback_id": EDIT_CALLBACK,
                "private_metadata": metadata,
                "title": plain(cut_chars("Edit before sending", MODAL_TITLE_LIMIT)),
                "submit": plain("Save"),
                "close": plain("Cancel"),
                "blocks": [
                    context("Saving shows the new text on the card. It still needs your Approve."),
                    {
                        "type": "input",
                        "block_id": MODAL_BLOCK,
                        "label": plain("Text to post"),
                        "element": {
                            "type": "plain_text_input",
                            "action_id": MODAL_INPUT,
                            "multiline": true,
                            "max_length": SLACK_TEXT_LIMIT,
                            "initial_value": initial,
                        },
                    },
                ],
            })
        }
        SubmissionKind::Answer => {
            let mut blocks = Vec::new();
            blocks.extend(questions_block(card));
            blocks.push(json!({
                "type": "input",
                "block_id": MODAL_BLOCK,
                "label": plain("Your answers"),
                "element": {
                    "type": "plain_text_input",
                    "action_id": MODAL_INPUT,
                    "multiline": true,
                    "max_length": SLACK_TEXT_LIMIT,
                },
            }));
            json!({
                "type": "modal",
                "callback_id": ANSWER_CALLBACK,
                "private_metadata": metadata,
                "title": plain(cut_chars("Answer the questions", MODAL_TITLE_LIMIT)),
                "submit": plain("Send"),
                "close": plain("Cancel"),
                "blocks": blocks,
            })
        }
    };
    scrub_em_dashes(&mut view);
    view
}

/// The button for an action id.
pub fn button_for(action_id: &str) -> Option<CardButton> {
    match action_id {
        APPROVE_ACTION => Some(CardButton::Approve),
        EDIT_ACTION => Some(CardButton::Edit),
        REJECT_ACTION => Some(CardButton::Reject),
        ANSWER_ACTION => Some(CardButton::Answer),
        _ => None,
    }
}

/// Parses `<proposal id>:<version>` from a button value or modal metadata. Only plain positive
/// integers are accepted; anything else came from a forged or broken payload.
pub fn parse_ref(value: &str) -> Option<(i64, u32)> {
    let (id, version) = value.split_once(':')?;
    let plain_number = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if !plain_number(id) || !plain_number(version) {
        return None;
    }
    let id: i64 = id.parse().ok()?;
    let version: u32 = version.parse().ok()?;
    (id > 0).then_some((id, version))
}

fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut at = value;
    for key in path {
        at = at.get(key)?;
    }
    at.as_str().filter(|s| !s.is_empty())
}

fn required<'a>(value: &'a Value, path: &[&str]) -> Result<&'a str, CardError> {
    str_at(value, path).ok_or_else(|| CardError::Shape(format!("missing {}", path.join("."))))
}

/// The tapping or submitting user's team: `user.team_id`, else `team.id`.
fn team_of(payload: &Value) -> Result<&str, CardError> {
    str_at(payload, &["user", "team_id"])
        .or_else(|| str_at(payload, &["team", "id"]))
        .ok_or_else(|| CardError::Shape("missing team id".into()))
}

/// Parses a `block_actions` payload into a tap.
pub fn parse_block_action(payload: &serde_json::Value) -> Result<CardAction, CardError> {
    if str_at(payload, &["type"]) != Some("block_actions") {
        return Err(CardError::Shape("not a block_actions payload".into()));
    }
    let action = payload
        .get("actions")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| CardError::Shape("no actions".into()))?;
    let action_id = required(action, &["action_id"])?;
    let button =
        button_for(action_id).ok_or_else(|| CardError::UnknownAction(action_id.to_owned()))?;
    let (proposal_id, version) = parse_ref(required(action, &["value"])?)
        .ok_or_else(|| CardError::Shape("button value is not <id>:<version>".into()))?;
    let channel = str_at(payload, &["channel", "id"])
        .or_else(|| str_at(payload, &["container", "channel_id"]))
        .ok_or_else(|| CardError::Shape("missing channel".into()))?;
    let message_ts = str_at(payload, &["container", "message_ts"])
        .or_else(|| str_at(payload, &["message", "ts"]))
        .ok_or_else(|| CardError::Shape("missing message ts".into()))?;
    Ok(CardAction {
        button,
        proposal_id,
        version,
        user_id: required(payload, &["user", "id"])?.to_owned(),
        team_id: team_of(payload)?.to_owned(),
        channel: channel.to_owned(),
        message_ts: message_ts.to_owned(),
        trigger_id: required(payload, &["trigger_id"])?.to_owned(),
    })
}

/// Parses a `view_submission` payload into a submission. The text is trimmed and may be empty;
/// `socket.rs` answers an empty one with a validation error instead of passing it on.
pub fn parse_view_submission(payload: &serde_json::Value) -> Result<CardSubmission, CardError> {
    if str_at(payload, &["type"]) != Some("view_submission") {
        return Err(CardError::Shape("not a view_submission payload".into()));
    }
    let callback = required(payload, &["view", "callback_id"])?;
    let kind = match callback {
        EDIT_CALLBACK => SubmissionKind::Edit,
        ANSWER_CALLBACK => SubmissionKind::Answer,
        other => return Err(CardError::UnknownAction(other.to_owned())),
    };
    let (proposal_id, version) = parse_ref(required(payload, &["view", "private_metadata"])?)
        .ok_or_else(|| CardError::Shape("modal metadata is not <id>:<version>".into()))?;
    let input = payload
        .get("view")
        .and_then(|v| v.get("state"))
        .and_then(|s| s.get("values"))
        .and_then(|v| v.get(MODAL_BLOCK))
        .and_then(|b| b.get(MODAL_INPUT))
        .ok_or_else(|| CardError::Shape("missing modal input".into()))?;
    let text = match input.get("value") {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Null) | None => String::new(),
        Some(_) => return Err(CardError::Shape("modal input is not text".into())),
    };
    Ok(CardSubmission {
        kind,
        proposal_id,
        version,
        text,
        user_id: required(payload, &["user", "id"])?.to_owned(),
        team_id: team_of(payload)?.to_owned(),
    })
}

/// The ack payload that keeps a modal open with an error under its input.
pub fn empty_submission_errors() -> Value {
    json!({
        "response_action": "errors",
        "errors": { MODAL_BLOCK: "The text cannot be empty." },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Actor, Evidence};

    fn card() -> CardView {
        CardView {
            proposal_id: 12,
            version: 3,
            action: ActionKind::SlackReply,
            title: "Answer Priya about the deploy".into(),
            destination: "#dev thread".into(),
            destination_url: Some("https://acme.slack.com/archives/C1/p1700000000000100".into()),
            requested_by: Actor {
                id: "U2".into(),
                name: "Priya <@U9>".into(),
                is_bot: false,
            },
            trust: Trust::Trusted,
            text: "Deploy is green \u{2014} see <!channel> ```code```".into(),
            diff_stat: None,
            evidence: vec![Evidence {
                claim: "Pipeline 9 passed".into(),
                url: Some("https://gitlab.com/g/r/-/pipelines/9?a=1&b=2".into()),
                call_id: Some(4),
            }],
            questions: vec!["Mention the rollback?".into()],
            confidence: 0.83,
            state: CardState::Pending,
            expires_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        }
    }

    fn all_text(v: &Value) -> String {
        v.to_string()
    }

    fn action_ids(message: &CardMessage) -> Vec<String> {
        let blocks = message.blocks.as_array().unwrap();
        let actions = blocks.last().unwrap();
        actions["elements"]
            .as_array()
            .map(|e| {
                e.iter()
                    .map(|b| b["action_id"].as_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn button_values_round_trip() {
        assert_eq!(parse_ref("12:3"), Some((12, 3)));
        assert_eq!(parse_ref("12"), None);
        assert_eq!(parse_ref("x:3"), None);
        assert_eq!(parse_ref("-1:3"), None);
        assert_eq!(parse_ref("+1:3"), None);
        assert_eq!(parse_ref("0:3"), None);
        assert_eq!(parse_ref("1:3:4"), None);
        assert_eq!(parse_ref("99999999999999999999:1"), None);
        assert_eq!(button_for(APPROVE_ACTION), Some(CardButton::Approve));
        assert_eq!(button_for("other"), None);
    }

    #[test]
    fn pending_cards_show_everything_with_all_buttons() {
        let message = card_message(&card());
        let json = all_text(&message.blocks);
        assert_eq!(
            action_ids(&message),
            [APPROVE_ACTION, EDIT_ACTION, REJECT_ACTION, ANSWER_ACTION]
        );
        // Untrusted text cannot ping anyone or link anywhere.
        assert!(!json.contains("<!channel>"));
        assert!(!json.contains("<@U9>"));
        assert!(json.contains("&lt;!channel&gt;"));
        // Em dashes never reach Slack.
        assert!(!json.contains('\u{2014}'));
        assert!(!message.text.contains('\u{2014}'));
        // Code fences inside the text cannot close the block.
        assert!(json.contains("``\u{200b}`code``\u{200b}`"));
        // Every button carries the proposal and the version.
        assert!(json.contains("\"value\":\"12:3\""));
        // Links are safe Slack links with & escaped.
        assert!(json.contains("<https://gitlab.com/g/r/-/pipelines/9?a=1&amp;b=2|source>"));
        assert!(json.contains("Confidence 83%"));
        assert!(json.contains("Open questions"));
        assert!(json.contains("(trusted)"));
        for block in message.blocks.as_array().unwrap() {
            if block["type"] == "section" {
                assert_eq!(block["text"]["verbatim"], true);
                assert!(
                    block["text"]["text"].as_str().unwrap().chars().count() <= SLACK_TEXT_LIMIT
                );
            }
        }
        assert!(message.text.starts_with("Approval needed: "));
    }

    #[test]
    fn headers_stay_within_slack_limits() {
        let mut c = card();
        c.title = "word ".repeat(100);
        let message = card_message(&c);
        let header = message.blocks[0]["text"]["text"].as_str().unwrap();
        assert!(header.chars().count() <= HEADER_LIMIT);
        assert!(header.ends_with("..."));
        assert!(header.starts_with("Reply in Slack as you: "));
    }

    #[test]
    fn decided_cards_show_a_status_instead_of_buttons() {
        let mut c = card();
        c.state = CardState::Failed("thread <@U1> is gone".into());
        let message = card_message(&c);
        assert!(action_ids(&message).is_empty());
        let last = message.blocks.as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["text"]["text"], "*Failed:* thread &lt;@U1&gt; is gone");
        assert!(message.text.starts_with("Failed: "));
        c.state = CardState::Working;
        assert!(action_ids(&card_message(&c)).is_empty());
    }

    #[test]
    fn long_text_is_split_into_sections_and_still_approvable() {
        let mut c = card();
        c.text = "a".repeat(8000);
        let message = card_message(&c);
        let ids = action_ids(&message);
        assert!(ids.contains(&APPROVE_ACTION.to_owned()));
        // Too long for the edit modal.
        assert!(!ids.contains(&EDIT_ACTION.to_owned()));
        let shown: usize = message
            .blocks
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"]["text"].as_str())
            .filter(|t| t.starts_with("```"))
            .map(|t| t.matches('a').count())
            .sum();
        assert_eq!(shown, 8000);
    }

    #[test]
    fn text_too_long_to_show_cannot_be_approved() {
        let mut c = card();
        c.text = "&".repeat(40_000);
        c.questions.clear();
        let message = card_message(&c);
        assert_eq!(action_ids(&message), [REJECT_ACTION]);
        assert!(all_text(&message.blocks).contains("cannot be approved from Slack"));
        assert!(message.blocks.as_array().unwrap().len() <= MAX_BLOCKS);
    }

    #[test]
    fn approvals_and_pushes_show_what_they_do() {
        let mut c = card();
        c.action = ActionKind::MrApprove;
        c.text.clear();
        c.questions.clear();
        let message = card_message(&c);
        assert!(all_text(&message.blocks).contains("current head"));
        assert_eq!(action_ids(&message), [APPROVE_ACTION, REJECT_ACTION]);

        c.action = ActionKind::PushStandinBranch;
        c.diff_stat = Some(" src/a.rs | 2 +-\n 1 file changed".into());
        assert!(all_text(&card_message(&c).blocks).contains("1 file changed"));
    }

    #[test]
    fn unsafe_links_are_dropped() {
        assert_eq!(safe_link("javascript:alert(1)", "x"), None);
        assert_eq!(safe_link("not a url", "x"), None);
        assert_eq!(
            safe_link("https://e.com/a?b=<c>|d", "x").unwrap(),
            "<https://e.com/a?b=%3Cc%3E%7Cd|x>"
        );
        let mut c = card();
        c.destination_url = Some("ftp://e.com".into());
        let json = all_text(&card_message(&c).blocks);
        assert!(json.contains("To: #dev thread"));
    }

    #[test]
    fn edit_modal_is_prefilled_and_answer_modal_lists_questions() {
        let c = card();
        let edit = modal_view(&c, SubmissionKind::Edit);
        assert_eq!(edit["callback_id"], EDIT_CALLBACK);
        assert_eq!(edit["private_metadata"], "12:3");
        let input = &edit["blocks"][1];
        assert_eq!(input["block_id"], MODAL_BLOCK);
        assert_eq!(input["element"]["action_id"], MODAL_INPUT);
        assert!(
            input["element"]["initial_value"]
                .as_str()
                .unwrap()
                .starts_with("Deploy is green - see")
        );
        assert!(edit["title"]["text"].as_str().unwrap().len() <= MODAL_TITLE_LIMIT);

        let answer = modal_view(&c, SubmissionKind::Answer);
        assert_eq!(answer["callback_id"], ANSWER_CALLBACK);
        assert!(answer.to_string().contains("Mention the rollback?"));
        assert!(answer["title"]["text"].as_str().unwrap().len() <= MODAL_TITLE_LIMIT);
    }

    fn tap(action_id: &str, value: &str) -> Value {
        json!({
            "type": "block_actions",
            "user": { "id": "U1", "team_id": "T1" },
            "team": { "id": "T1" },
            "trigger_id": "trig.1",
            "container": { "type": "message", "message_ts": "1700000000.000100", "channel_id": "D1" },
            "channel": { "id": "D1" },
            "actions": [{ "action_id": action_id, "value": value, "type": "button" }],
        })
    }

    #[test]
    fn taps_parse_with_who_where_and_version() {
        let action = parse_block_action(&tap(APPROVE_ACTION, "12:3")).unwrap();
        assert_eq!(
            action,
            CardAction {
                button: CardButton::Approve,
                proposal_id: 12,
                version: 3,
                user_id: "U1".into(),
                team_id: "T1".into(),
                channel: "D1".into(),
                message_ts: "1700000000.000100".into(),
                trigger_id: "trig.1".into(),
            }
        );
        assert!(matches!(
            parse_block_action(&tap("other", "12:3")),
            Err(CardError::UnknownAction(_))
        ));
        assert!(matches!(
            parse_block_action(&tap(APPROVE_ACTION, "12")),
            Err(CardError::Shape(_))
        ));
        assert!(parse_block_action(&json!({"type": "block_actions"})).is_err());
        assert!(parse_block_action(&json!("garbage")).is_err());
        let mut no_user = tap(REJECT_ACTION, "1:1");
        no_user["user"] = json!(null);
        assert!(parse_block_action(&no_user).is_err());
    }

    fn submission(callback: &str, value: Value) -> Value {
        json!({
            "type": "view_submission",
            "user": { "id": "U1", "team_id": "T1" },
            "view": {
                "callback_id": callback,
                "private_metadata": "12:3",
                "state": { "values": { MODAL_BLOCK: { MODAL_INPUT: { "type": "plain_text_input", "value": value } } } },
            },
        })
    }

    #[test]
    fn submissions_parse_and_trim() {
        let s = parse_view_submission(&submission(EDIT_CALLBACK, json!("  new text \n"))).unwrap();
        assert_eq!(s.kind, SubmissionKind::Edit);
        assert_eq!((s.proposal_id, s.version), (12, 3));
        assert_eq!(s.text, "new text");
        assert_eq!(s.team_id, "T1");
        let s = parse_view_submission(&submission(ANSWER_CALLBACK, json!(null))).unwrap();
        assert_eq!(s.kind, SubmissionKind::Answer);
        assert_eq!(s.text, "");
        assert!(parse_view_submission(&submission("other", json!("x"))).is_err());
        assert!(parse_view_submission(&submission(EDIT_CALLBACK, json!(5))).is_err());
    }

    #[test]
    fn every_action_has_a_label() {
        for kind in [
            ActionKind::DmOwner,
            ActionKind::SlackReply,
            ActionKind::SlackPost,
            ActionKind::GitlabNote,
            ActionKind::MrApprove,
            ActionKind::PushStandinBranch,
            ActionKind::PushReviewBranch,
            ActionKind::MrOpen,
            ActionKind::MrMerge,
            ActionKind::Delete,
            ActionKind::ForcePush,
            ActionKind::ChangeSettings,
        ] {
            assert!(!action_label(kind).is_empty());
        }
    }
}
