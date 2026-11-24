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
//! 1. config overrides (only `push_standin_branch` may be loosened, to `auto`),
//! 2. target checks: `dm_owner` must target `OwnerDm`; `push_standin_branch` must name a branch
//!    under `standin/`; text actions must have non-empty text; push actions must have a prepared
//!    change. A failed check is `refuse`.
//! 3. the model's `ask_owner` flag and open questions turn `auto` into `ask`,
//! 4. a confidence below `AUTO_MIN_CONFIDENCE` turns `auto` into `ask`.

#![allow(unused_variables)] // Stubs: remove once implemented.

use std::collections::BTreeMap;

use crate::config::PolicyConfig;
use crate::model::{ActionKind, Lane, PolicyDecision, ProposalDraft, Trust};

/// Below this confidence nothing runs without a tap.
pub const AUTO_MIN_CONFIDENCE: f64 = 0.8;
/// Branches the owner lane may push to without them being "branches other people review".
pub const STANDIN_BRANCH_PREFIX: &str = "standin/";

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    overrides: BTreeMap<ActionKind, PolicyDecision>,
}

impl Policy {
    /// Checks the overrides against the rules and builds the table.
    pub fn from_config(config: &PolicyConfig) -> Result<Policy, Vec<PolicyError>> {
        todo!()
    }

    /// The default decision for an action in a lane, before overrides and checks.
    pub fn default_for(action: ActionKind, lane: Lane) -> PolicyDecision {
        todo!()
    }

    /// True when config may set this action to `decision`.
    pub fn override_allowed(action: ActionKind, decision: PolicyDecision) -> bool {
        todo!()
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
        todo!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standin_branch_prefix_is_namespaced() {
        assert!(STANDIN_BRANCH_PREFIX.ends_with('/'));
        const { assert!(AUTO_MIN_CONFIDENCE > 0.5 && AUTO_MIN_CONFIDENCE < 1.0) };
    }
}
