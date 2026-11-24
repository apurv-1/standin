//! The policy table: what may happen without the owner's tap.
//!
//! Owner: the policy and executor engineer (also owns `executor.rs` and `repos.rs`).
//! Implements no trait. Pure functions over model types.
//!
//! The table maps action kind, lane and trust tier to `auto`, `ask` or `refuse`. Defaults, from
//! docs/design.md:
//!
//! | Action | Owner lane | Research lane |
//! | --- | --- | --- |
//! | `dm_owner` | auto | auto |
//! | `slack_reply`, `slack_post` | ask, config cannot loosen | ask, config cannot loosen |
//! | `gitlab_note` | ask | ask |
//! | `mr_approve` | ask | ask |
//! | `push_standin_branch` | ask, config may set auto | refuse |
//! | `push_review_branch` | ask, with a diff card | refuse |
//! | `mr_open` | ask | refuse |
//! | `mr_merge`, `delete`, `force_push`, `change_settings` | refuse | refuse |
//!
//! The research lane cannot prepare commits, so every push or MR from it is refused.
//!
//! Then, in order, each step can only make the decision stricter:
//! 1. config overrides (only `push_standin_branch` may be loosened, to `auto`, and only for work
//!    the owner asked for in the owner lane),
//! 2. target checks: `dm_owner` must target `OwnerDm`; `push_standin_branch` must name a branch
//!    under `standin/`; text actions must have non-empty text; push actions must have a prepared
//!    change. A failed check is `refuse`.
//! 3. the trust tier: only the owner's own requests can run without a tap, apart from answers in
//!    the owner's DM. A promoted run is judged by the least trusted author of its conversation,
//!    never by the owner's "do it" (see `handlers::requester`).
//! 4. the model's `ask_owner` flag and open questions turn `auto` into `ask`,
//! 5. a confidence below `AUTO_MIN_CONFIDENCE` turns `auto` into `ask`.
//!
//! Steps 4 and 5 skip an answer in the owner's DM, which already is the owner's look.
//!
//! The hard floors (Slack posts as the owner stay `ask`, refused kinds stay refused, the research
//! lane never pushes or opens an MR) are applied after the overrides, so no config can lower them.

use std::collections::BTreeMap;

use crate::config::PolicyConfig;
use crate::model::{ActionKind, ActionTarget, Lane, PolicyDecision, ProposalDraft, Trust};

/// Below this confidence nothing runs without a tap.
pub const AUTO_MIN_CONFIDENCE: f64 = 0.8;
/// Branches the owner lane may push to without them being "branches other people review".
pub const STANDIN_BRANCH_PREFIX: &str = "standin/";

/// Every action kind, for tests and for listing the table.
pub const ALL_ACTIONS: [ActionKind; 12] = [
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
];

/// A policy config that breaks the rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("policy.overrides.{action:?}: {reason}")]
pub struct PolicyError {
    pub action: ActionKind,
    pub reason: String,
}

/// The outcome for one proposal, with a reason for the card and the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub decision: PolicyDecision,
    pub reason: String,
}

/// The loaded policy table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Policy {
    overrides: BTreeMap<ActionKind, PolicyDecision>,
}

/// Kinds that are refused in every lane, whatever the config says.
fn always_refused(action: ActionKind) -> bool {
    matches!(
        action,
        ActionKind::MrMerge
            | ActionKind::Delete
            | ActionKind::ForcePush
            | ActionKind::ChangeSettings
    )
}

/// Kinds that need a commit prepared in a worktree.
fn needs_prepared_change(action: ActionKind) -> bool {
    matches!(
        action,
        ActionKind::PushStandinBranch | ActionKind::PushReviewBranch
    )
}

/// Kinds whose whole content is `text`.
fn is_text_action(action: ActionKind) -> bool {
    matches!(
        action,
        ActionKind::DmOwner
            | ActionKind::SlackReply
            | ActionKind::SlackPost
            | ActionKind::GitlabNote
    )
}

/// The least strict decision an action can have in any lane. Config may only ask for this or
/// something stricter, apart from the one documented loosening.
fn loosest_default(action: ActionKind) -> PolicyDecision {
    Policy::default_for(action, Lane::Owner).min(Policy::default_for(action, Lane::Research))
}

impl Policy {
    /// Checks the overrides against the rules and builds the table.
    pub fn from_config(config: &PolicyConfig) -> Result<Policy, Vec<PolicyError>> {
        let errors: Vec<PolicyError> = config
            .overrides
            .iter()
            .filter(|(action, decision)| !Policy::override_allowed(**action, **decision))
            .map(|(action, decision)| PolicyError {
                action: *action,
                reason: override_problem(*action, *decision),
            })
            .collect();
        if errors.is_empty() {
            Ok(Policy {
                overrides: config.overrides.clone(),
            })
        } else {
            Err(errors)
        }
    }

    /// The default decision for an action in a lane, before overrides and checks.
    pub fn default_for(action: ActionKind, lane: Lane) -> PolicyDecision {
        use ActionKind::*;
        use PolicyDecision::*;
        match (action, lane) {
            (DmOwner, _) => Auto,
            (SlackReply | SlackPost | GitlabNote | MrApprove, _) => Ask,
            (PushStandinBranch | PushReviewBranch | MrOpen, Lane::Owner) => Ask,
            (PushStandinBranch | PushReviewBranch | MrOpen, Lane::Research) => Refuse,
            (MrMerge | Delete | ForcePush | ChangeSettings, _) => Refuse,
        }
    }

    /// True when config may set this action to `decision`.
    pub fn override_allowed(action: ActionKind, decision: PolicyDecision) -> bool {
        if action == ActionKind::PushStandinBranch && decision == PolicyDecision::Auto {
            return true;
        }
        decision >= loosest_default(action)
    }

    /// The decision for an action in a lane after config, before looking at the proposal.
    /// The hard floors are applied last, so a config can never lower them.
    pub fn table_decision(&self, action: ActionKind, lane: Lane) -> PolicyDecision {
        let default = Policy::default_for(action, lane);
        let configured = match self.overrides.get(&action) {
            // The only loosening: the owner lets standin push its own branches for owner requests.
            Some(PolicyDecision::Auto)
                if action == ActionKind::PushStandinBranch && lane == Lane::Owner =>
            {
                PolicyDecision::Auto
            }
            Some(decision) => default.stricter(*decision),
            None => default,
        };
        configured.stricter(hard_floor(action, lane))
    }

    /// Decides one proposal. `has_prepared_change` tells whether the handler attached a
    /// `PreparedChange` for push and MR actions.
    pub fn decide(
        &self,
        draft: &ProposalDraft,
        lane: Lane,
        trust: Trust,
        has_prepared_change: bool,
    ) -> Verdict {
        let action = draft.action;
        let table = self.table_decision(action, lane);
        if table == PolicyDecision::Refuse {
            return refuse(refusal_reason(action, lane));
        }

        if let Err(problem) = check_target(draft, has_prepared_change) {
            return refuse(problem);
        }

        let mut verdict = Verdict {
            decision: table,
            reason: match table {
                PolicyDecision::Auto => "policy allows this without a tap".to_owned(),
                _ => table_ask_reason(action).to_owned(),
            },
        };

        let mut tighten = |reason: String| {
            if verdict.decision == PolicyDecision::Auto {
                verdict.decision = PolicyDecision::Ask;
                verdict.reason = reason;
            }
        };

        // Answers in the owner's DM are standin talking to the owner, whoever wrote the input.
        if action != ActionKind::DmOwner && trust != Trust::Owner {
            tighten(format!(
                "the request came from a {} person, not from the owner",
                trust_word(trust)
            ));
        }
        // The model's doubt guards what goes out to other people. An answer in the owner's DM
        // already is the owner's look, and its open questions are posted with it.
        let doubt_applies = action != ActionKind::DmOwner;
        if doubt_applies && draft.ask_owner {
            tighten("the model asked for your look before this goes out".to_owned());
        }
        if doubt_applies && draft.questions.iter().any(|q| !q.trim().is_empty()) {
            tighten("the run has open questions for you".to_owned());
        }
        // NaN is not a confidence, so it fails this check too.
        if doubt_applies && (draft.confidence.is_nan() || draft.confidence < AUTO_MIN_CONFIDENCE) {
            tighten(format!(
                "confidence {:.2} is below {AUTO_MIN_CONFIDENCE}",
                draft.confidence
            ));
        }
        verdict
    }
}

/// What a lane can never do, whatever the config says.
fn hard_floor(action: ActionKind, lane: Lane) -> PolicyDecision {
    use ActionKind::*;
    match (action, lane) {
        _ if always_refused(action) => PolicyDecision::Refuse,
        (PushStandinBranch | PushReviewBranch | MrOpen, Lane::Research) => PolicyDecision::Refuse,
        (SlackReply | SlackPost, _) => PolicyDecision::Ask,
        (PushReviewBranch | MrApprove | MrOpen | GitlabNote, _) => PolicyDecision::Ask,
        _ => PolicyDecision::Auto,
    }
}

fn override_problem(action: ActionKind, decision: PolicyDecision) -> String {
    match action {
        ActionKind::SlackReply | ActionKind::SlackPost => {
            "Slack posts in your name always wait for your tap; only \"refuse\" may be set".to_owned()
        }
        _ if always_refused(action) => "this action is always refused and cannot be allowed".to_owned(),
        _ => format!(
            "{decision:?} is looser than the default {:?}; only push_standin_branch may be set to auto",
            loosest_default(action)
        )
        .to_lowercase(),
    }
}

fn refuse(reason: impl Into<String>) -> Verdict {
    Verdict {
        decision: PolicyDecision::Refuse,
        reason: reason.into(),
    }
}

fn refusal_reason(action: ActionKind, lane: Lane) -> String {
    if always_refused(action) {
        return "standin never merges, deletes, force-pushes or changes settings".to_owned();
    }
    if lane == Lane::Research && Policy::default_for(action, lane) == PolicyDecision::Refuse {
        return "research lane work cannot push or open merge requests; reply \"do it\" to move it to the owner lane".to_owned();
    }
    "your policy config refuses this action".to_owned()
}

fn table_ask_reason(action: ActionKind) -> &'static str {
    match action {
        ActionKind::SlackReply | ActionKind::SlackPost => {
            "Slack posts in your name always wait for your tap"
        }
        ActionKind::PushReviewBranch => "pushes to a branch other people review wait for your tap",
        _ => "policy asks for your tap",
    }
}

fn trust_word(trust: Trust) -> &'static str {
    match trust {
        Trust::Owner => "owner",
        Trust::Trusted => "trusted",
        Trust::Other => "other",
    }
}

/// Checks that the proposal's shape fits its action. A failure refuses the proposal.
fn check_target(draft: &ProposalDraft, has_prepared_change: bool) -> Result<(), String> {
    let action = draft.action;
    if is_text_action(action) && draft.text.as_deref().is_none_or(|t| t.trim().is_empty()) {
        return Err("the proposal has no text".to_owned());
    }
    match (action, &draft.target) {
        (ActionKind::DmOwner, ActionTarget::OwnerDm) => Ok(()),
        (ActionKind::DmOwner, _) => {
            Err("an answer to the owner must go to the owner's DM".to_owned())
        }
        (ActionKind::SlackReply, ActionTarget::Slack { thread_ts, .. }) => {
            if thread_ts.as_deref().is_some_and(|ts| !ts.trim().is_empty()) {
                Ok(())
            } else {
                Err("a Slack reply needs a thread".to_owned())
            }
        }
        (ActionKind::SlackPost, ActionTarget::Slack { thread_ts, .. }) => {
            if thread_ts.is_none() {
                Ok(())
            } else {
                Err("a new Slack message cannot name a thread; use slack_reply".to_owned())
            }
        }
        (ActionKind::SlackReply | ActionKind::SlackPost, _) => {
            Err("a Slack action must target a Slack conversation".to_owned())
        }
        (
            ActionKind::GitlabNote,
            ActionTarget::GitlabMr { .. } | ActionTarget::GitlabIssue { .. },
        ) => Ok(()),
        (ActionKind::GitlabNote, _) => {
            Err("a GitLab comment must target a merge request or an issue".to_owned())
        }
        (ActionKind::MrApprove, ActionTarget::GitlabMr { .. }) => Ok(()),
        (ActionKind::MrApprove, _) => Err("an approval must target a merge request".to_owned()),
        (
            ActionKind::PushStandinBranch | ActionKind::PushReviewBranch | ActionKind::MrOpen,
            ActionTarget::GitlabBranch { project, branch },
        ) => check_change(draft, project, branch, has_prepared_change),
        (ActionKind::PushStandinBranch | ActionKind::PushReviewBranch | ActionKind::MrOpen, _) => {
            Err("a push or merge request must target a branch".to_owned())
        }
        (_, _) if always_refused(action) => Err("this action is always refused".to_owned()),
        _ => Err("unsupported action".to_owned()),
    }
}

fn check_change(
    draft: &ProposalDraft,
    project: &str,
    branch: &str,
    has_prepared_change: bool,
) -> Result<(), String> {
    let action = draft.action;
    let Some(change) = &draft.change else {
        return Err("the proposal has no change".to_owned());
    };
    if change.project != project || change.branch != branch {
        return Err("the change names another project or branch than the target".to_owned());
    }
    let standin_branch =
        branch.starts_with(STANDIN_BRANCH_PREFIX) && branch.len() > STANDIN_BRANCH_PREFIX.len();
    match action {
        ActionKind::PushStandinBranch if !standin_branch => {
            return Err(format!(
                "push_standin_branch only pushes to branches under {STANDIN_BRANCH_PREFIX}"
            ));
        }
        ActionKind::PushReviewBranch if standin_branch => {
            return Err("a standin/ branch is pushed with push_standin_branch".to_owned());
        }
        ActionKind::MrOpen => {
            if change
                .mr_title
                .as_deref()
                .is_none_or(|t| t.trim().is_empty())
            {
                return Err("a merge request needs a title".to_owned());
            }
            if change.branch == change.base_branch {
                return Err(
                    "a merge request needs a source branch other than its target".to_owned(),
                );
            }
        }
        _ => {}
    }
    if needs_prepared_change(action) && !has_prepared_change {
        return Err("no commit was prepared for this push".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChangeSpec;
    use ActionKind::*;
    use PolicyDecision::*;

    #[test]
    fn standin_branch_prefix_is_namespaced() {
        assert!(STANDIN_BRANCH_PREFIX.ends_with('/'));
        const { assert!(AUTO_MIN_CONFIDENCE > 0.5 && AUTO_MIN_CONFIDENCE < 1.0) };
    }

    fn change(project: &str, branch: &str) -> ChangeSpec {
        ChangeSpec {
            project: project.into(),
            branch: branch.into(),
            base_branch: "main".into(),
            commit_message: "fix: thing".into(),
            mr_title: Some("fix: thing".into()),
            mr_description: Some("why".into()),
        }
    }

    /// A draft that passes every target check for its action, with full confidence.
    fn valid(action: ActionKind) -> ProposalDraft {
        let (target, text, change) = match action {
            DmOwner => (ActionTarget::OwnerDm, Some("done".to_owned()), None),
            SlackReply => (
                ActionTarget::Slack {
                    channel: "C1".into(),
                    thread_ts: Some("1.2".into()),
                },
                Some("hi".to_owned()),
                None,
            ),
            SlackPost => (
                ActionTarget::Slack {
                    channel: "C1".into(),
                    thread_ts: None,
                },
                Some("hi".to_owned()),
                None,
            ),
            GitlabNote => (
                ActionTarget::GitlabMr {
                    project: "g/r".into(),
                    iid: 1,
                    discussion_id: None,
                },
                Some("looks fine".to_owned()),
                None,
            ),
            MrApprove => (
                ActionTarget::GitlabMr {
                    project: "g/r".into(),
                    iid: 1,
                    discussion_id: None,
                },
                None,
                None,
            ),
            PushStandinBranch | MrOpen => (
                ActionTarget::GitlabBranch {
                    project: "g/r".into(),
                    branch: "standin/fix-x".into(),
                },
                None,
                Some(change("g/r", "standin/fix-x")),
            ),
            PushReviewBranch => (
                ActionTarget::GitlabBranch {
                    project: "g/r".into(),
                    branch: "feature".into(),
                },
                None,
                Some(change("g/r", "feature")),
            ),
            MrMerge | Delete | ForcePush | ChangeSettings => (
                ActionTarget::GitlabMr {
                    project: "g/r".into(),
                    iid: 1,
                    discussion_id: None,
                },
                None,
                None,
            ),
        };
        ProposalDraft {
            action,
            target,
            text,
            change,
            confidence: 1.0,
            questions: vec![],
            evidence: vec![],
            ask_owner: false,
        }
    }

    fn auto_standin() -> Policy {
        let mut overrides = BTreeMap::new();
        overrides.insert(PushStandinBranch, Auto);
        Policy::from_config(&PolicyConfig { overrides }).unwrap()
    }

    #[test]
    fn default_table_matches_the_design() {
        let expected = [
            (DmOwner, Auto, Auto),
            (SlackReply, Ask, Ask),
            (SlackPost, Ask, Ask),
            (GitlabNote, Ask, Ask),
            (MrApprove, Ask, Ask),
            (PushStandinBranch, Ask, Refuse),
            (PushReviewBranch, Ask, Refuse),
            (MrOpen, Ask, Refuse),
            (MrMerge, Refuse, Refuse),
            (Delete, Refuse, Refuse),
            (ForcePush, Refuse, Refuse),
            (ChangeSettings, Refuse, Refuse),
        ];
        assert_eq!(expected.len(), ALL_ACTIONS.len());
        for (action, owner, research) in expected {
            assert_eq!(
                Policy::default_for(action, Lane::Owner),
                owner,
                "{action:?}"
            );
            assert_eq!(
                Policy::default_for(action, Lane::Research),
                research,
                "{action:?}"
            );
        }
    }

    /// Every cell of the table: each action, in each lane, for each tier, with the default policy
    /// and with `push_standin_branch = auto`, for a well-formed confident draft.
    #[test]
    fn every_policy_cell() {
        let tiers = [Trust::Owner, Trust::Trusted, Trust::Other];
        for policy_auto in [false, true] {
            let policy = if policy_auto {
                auto_standin()
            } else {
                Policy::default()
            };
            for action in ALL_ACTIONS {
                for lane in [Lane::Owner, Lane::Research] {
                    for trust in tiers {
                        let verdict = policy.decide(&valid(action), lane, trust, true);
                        let expected = match (action, lane, trust) {
                            (MrMerge | Delete | ForcePush | ChangeSettings, _, _) => Refuse,
                            (PushStandinBranch | PushReviewBranch | MrOpen, Lane::Research, _) => {
                                Refuse
                            }
                            (DmOwner, _, _) => Auto,
                            (PushStandinBranch, Lane::Owner, Trust::Owner) if policy_auto => Auto,
                            _ => Ask,
                        };
                        assert_eq!(
                            verdict.decision, expected,
                            "{action:?} {lane:?} {trust:?} auto={policy_auto}: {}",
                            verdict.reason
                        );
                        assert!(!verdict.reason.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn overrides_may_only_tighten_except_standin_pushes() {
        for action in ALL_ACTIONS {
            for decision in [Auto, Ask, Refuse] {
                let allowed = Policy::override_allowed(action, decision);
                let expected = match (action, decision) {
                    (PushStandinBranch, _) => true,
                    (_, Refuse) => true,
                    (DmOwner, _) => true,
                    (_, Ask) => !always_refused(action),
                    (_, Auto) => false,
                };
                assert_eq!(allowed, expected, "{action:?} -> {decision:?}");
            }
        }
    }

    #[test]
    fn config_cannot_loosen_slack_posts_or_refused_kinds() {
        let mut overrides = BTreeMap::new();
        overrides.insert(SlackReply, Auto);
        overrides.insert(SlackPost, Auto);
        overrides.insert(MrMerge, Ask);
        overrides.insert(GitlabNote, Auto);
        let errors = Policy::from_config(&PolicyConfig { overrides }).unwrap_err();
        let actions: Vec<_> = errors.iter().map(|e| e.action).collect();
        assert_eq!(actions, vec![SlackReply, SlackPost, GitlabNote, MrMerge]);
        assert!(errors.iter().all(|e| !e.reason.contains('\u{2014}')));
    }

    #[test]
    fn hard_floors_hold_even_with_a_forged_table() {
        // A table built without validation still cannot lower the floors.
        let mut overrides = BTreeMap::new();
        for action in ALL_ACTIONS {
            overrides.insert(action, Auto);
        }
        let policy = Policy { overrides };
        for action in [
            SlackReply,
            SlackPost,
            GitlabNote,
            MrApprove,
            PushReviewBranch,
            MrOpen,
        ] {
            assert_eq!(
                policy.table_decision(action, Lane::Owner),
                Ask,
                "{action:?}"
            );
        }
        for action in [MrMerge, Delete, ForcePush, ChangeSettings] {
            assert_eq!(policy.table_decision(action, Lane::Owner), Refuse);
        }
        for action in [PushStandinBranch, PushReviewBranch, MrOpen] {
            assert_eq!(policy.table_decision(action, Lane::Research), Refuse);
        }
        assert_eq!(policy.table_decision(PushStandinBranch, Lane::Owner), Auto);
    }

    #[test]
    fn stricter_overrides_apply() {
        let mut overrides = BTreeMap::new();
        overrides.insert(DmOwner, Ask);
        overrides.insert(GitlabNote, Refuse);
        let policy = Policy::from_config(&PolicyConfig { overrides }).unwrap();
        let dm = policy.decide(&valid(DmOwner), Lane::Owner, Trust::Owner, false);
        assert_eq!(dm.decision, Ask);
        let note = policy.decide(&valid(GitlabNote), Lane::Owner, Trust::Owner, false);
        assert_eq!(note.decision, Refuse);
        assert!(note.reason.contains("config"));
    }

    #[test]
    fn model_doubt_only_tightens() {
        let policy = auto_standin();
        let base = valid(PushStandinBranch);
        assert_eq!(
            policy
                .decide(&base, Lane::Owner, Trust::Owner, true)
                .decision,
            Auto
        );

        let asked = ProposalDraft {
            ask_owner: true,
            ..base.clone()
        };
        assert_eq!(
            policy
                .decide(&asked, Lane::Owner, Trust::Owner, true)
                .decision,
            Ask
        );

        let questions = ProposalDraft {
            questions: vec!["which branch?".into()],
            ..base.clone()
        };
        assert_eq!(
            policy
                .decide(&questions, Lane::Owner, Trust::Owner, true)
                .decision,
            Ask
        );

        let blank_question = ProposalDraft {
            questions: vec!["  ".into()],
            ..base.clone()
        };
        assert_eq!(
            policy
                .decide(&blank_question, Lane::Owner, Trust::Owner, true)
                .decision,
            Auto
        );

        for confidence in [0.79, 0.0, -1.0, f64::NAN] {
            let unsure = ProposalDraft {
                confidence,
                ..base.clone()
            };
            let verdict = policy.decide(&unsure, Lane::Owner, Trust::Owner, true);
            assert_eq!(verdict.decision, Ask, "{confidence}");
        }

        // An answer to the owner goes out with its questions, whatever the model's doubt.
        let answer = ProposalDraft {
            questions: vec!["which repo?".into()],
            ask_owner: true,
            confidence: 0.1,
            ..valid(DmOwner)
        };
        assert_eq!(
            policy
                .decide(&answer, Lane::Owner, Trust::Owner, true)
                .decision,
            Auto
        );

        // A model that claims no doubt cannot loosen anything.
        let slack = valid(SlackReply);
        assert_eq!(
            policy
                .decide(&slack, Lane::Owner, Trust::Owner, false)
                .decision,
            Ask
        );
        // Doubt never turns a refusal into an ask.
        let merge = ProposalDraft {
            ask_owner: true,
            ..valid(MrMerge)
        };
        assert_eq!(
            policy
                .decide(&merge, Lane::Owner, Trust::Owner, false)
                .decision,
            Refuse
        );
    }

    #[test]
    fn dm_answers_go_out_even_when_the_model_is_unsure() {
        // Approving an answer card would only post the same text in the same DM.
        let policy = Policy::default();
        let unsure = ProposalDraft {
            confidence: 0.2,
            ..valid(DmOwner)
        };
        assert_eq!(
            policy
                .decide(&unsure, Lane::Research, Trust::Other, false)
                .decision,
            Auto
        );
        assert_eq!(
            policy
                .decide(&valid(DmOwner), Lane::Research, Trust::Other, false)
                .decision,
            Auto
        );
    }

    #[test]
    fn target_checks_refuse_malformed_proposals() {
        let policy = auto_standin();
        let decide = |draft: &ProposalDraft, prepared: bool| {
            policy.decide(draft, Lane::Owner, Trust::Owner, prepared)
        };

        let dm_elsewhere = ProposalDraft {
            target: ActionTarget::Slack {
                channel: "C1".into(),
                thread_ts: None,
            },
            ..valid(DmOwner)
        };
        assert_eq!(decide(&dm_elsewhere, false).decision, Refuse);

        for action in [DmOwner, SlackReply, SlackPost, GitlabNote] {
            for text in [None, Some(String::new()), Some(" \n ".to_owned())] {
                let empty = ProposalDraft {
                    text,
                    ..valid(action)
                };
                assert_eq!(decide(&empty, false).decision, Refuse, "{action:?}");
            }
        }

        let reply_without_thread = ProposalDraft {
            target: ActionTarget::Slack {
                channel: "C1".into(),
                thread_ts: Some(String::new()),
            },
            ..valid(SlackReply)
        };
        assert_eq!(decide(&reply_without_thread, false).decision, Refuse);

        let post_with_thread = ProposalDraft {
            target: ActionTarget::Slack {
                channel: "C1".into(),
                thread_ts: Some("1.2".into()),
            },
            ..valid(SlackPost)
        };
        assert_eq!(decide(&post_with_thread, false).decision, Refuse);

        let note_on_branch = ProposalDraft {
            target: ActionTarget::GitlabBranch {
                project: "g/r".into(),
                branch: "x".into(),
            },
            ..valid(GitlabNote)
        };
        assert_eq!(decide(&note_on_branch, false).decision, Refuse);

        let approve_issue = ProposalDraft {
            target: ActionTarget::GitlabIssue {
                project: "g/r".into(),
                iid: 1,
                discussion_id: None,
            },
            ..valid(MrApprove)
        };
        assert_eq!(decide(&approve_issue, false).decision, Refuse);

        // push_standin_branch outside standin/ is refused, even with auto in config.
        let outside = ProposalDraft {
            target: ActionTarget::GitlabBranch {
                project: "g/r".into(),
                branch: "main".into(),
            },
            change: Some(change("g/r", "main")),
            ..valid(PushStandinBranch)
        };
        assert_eq!(decide(&outside, true).decision, Refuse);
        let bare_prefix = ProposalDraft {
            target: ActionTarget::GitlabBranch {
                project: "g/r".into(),
                branch: "standin/".into(),
            },
            change: Some(change("g/r", "standin/")),
            ..valid(PushStandinBranch)
        };
        assert_eq!(decide(&bare_prefix, true).decision, Refuse);

        // Pushes need a prepared commit.
        assert_eq!(decide(&valid(PushStandinBranch), false).decision, Refuse);
        assert_eq!(decide(&valid(PushReviewBranch), false).decision, Refuse);
        // An MR for an existing branch needs no commit.
        assert_eq!(decide(&valid(MrOpen), false).decision, Ask);

        let no_change = ProposalDraft {
            change: None,
            ..valid(PushReviewBranch)
        };
        assert_eq!(decide(&no_change, true).decision, Refuse);

        let mismatched = ProposalDraft {
            change: Some(change("g/other", "feature")),
            ..valid(PushReviewBranch)
        };
        assert_eq!(decide(&mismatched, true).decision, Refuse);

        let review_on_standin = ProposalDraft {
            target: ActionTarget::GitlabBranch {
                project: "g/r".into(),
                branch: "standin/x".into(),
            },
            change: Some(change("g/r", "standin/x")),
            ..valid(PushReviewBranch)
        };
        assert_eq!(decide(&review_on_standin, true).decision, Refuse);

        let untitled = ProposalDraft {
            change: Some(ChangeSpec {
                mr_title: Some(" ".into()),
                ..change("g/r", "standin/fix-x")
            }),
            ..valid(MrOpen)
        };
        assert_eq!(decide(&untitled, false).decision, Refuse);

        let onto_itself = ProposalDraft {
            change: Some(ChangeSpec {
                base_branch: "standin/fix-x".into(),
                ..change("g/r", "standin/fix-x")
            }),
            ..valid(MrOpen)
        };
        assert_eq!(decide(&onto_itself, false).decision, Refuse);
    }

    #[test]
    fn reasons_never_carry_the_em_dash() {
        let policy = Policy::default();
        for action in ALL_ACTIONS {
            for lane in [Lane::Owner, Lane::Research] {
                let verdict = policy.decide(&valid(action), lane, Trust::Other, true);
                assert!(!verdict.reason.contains('\u{2014}'));
            }
        }
    }
}
