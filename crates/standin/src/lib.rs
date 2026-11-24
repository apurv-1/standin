//! standin v2: connects the Slack and GitLab messages addressed to you with Claude Code running on
//! your own machine. See docs/design.md for the spec.
//!
//! Module ownership, so parallel work never collides:
//!
//! | Files | Owner |
//! | --- | --- |
//! | `model.rs`, `traits.rs` | skeleton author, frozen |
//! | `store.rs` | store engineer |
//! | `config.rs`, `secrets.rs` | config and secrets engineer |
//! | `slack/*` | Slack engineer |
//! | `gitlab/*` | GitLab engineer |
//! | `harness/*`, `bridge/*` | harness and bridge engineer |
//! | `policy.rs`, `executor.rs`, `repos.rs` | policy and executor engineer |
//! | `handlers/*` | handlers engineer |
//! | `daemon.rs`, `cli.rs`, `doctor.rs`, `service.rs`, `power.rs`, `main.rs` | integrator |
//!
//! Every module codes against `model` and `traits` only, never against another module's internals.

pub mod bridge;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod executor;
pub mod gitlab;
pub mod handlers;
pub mod harness;
pub mod model;
pub mod policy;
pub mod power;
pub mod repos;
pub mod secrets;
pub mod service;
pub mod slack;
pub mod store;
pub mod traits;
