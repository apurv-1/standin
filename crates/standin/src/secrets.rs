//! Secrets: the Slack and GitLab tokens.
//!
//! Owner: the config and secrets engineer (also owns `config.rs`).
//! Implements no trait from `traits.rs`; it defines its own `SecretSource` seam for tests.
//!
//! Sources, in order:
//! 1. the macOS Keychain, generic passwords with service `standin` and the account names below,
//! 2. the `.env` file in the home directory, the fallback on other platforms and for development.
//!
//! Rules:
//! - A secret's `Debug` and `Display` never print the value.
//! - Secrets never go into the environment of a Claude child process; `harness/claude.rs` builds
//!   that environment from an allowlist, and nothing here exports variables.
//! - `.env` parsing follows v1: `KEY=value`, optional `export`, optional matching quotes,
//!   `#` comments and blank lines ignored.
//! - The `.env` file must not be readable by group or others; `load` refuses it otherwise.

#![allow(unused_variables)] // Stubs: remove once implemented.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// The Keychain service name.
pub const KEYCHAIN_SERVICE: &str = "standin";

/// The secrets standin needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SecretName {
    /// `xoxb-`: the bot. Cards and answers in the owner's DM.
    SlackBotToken,
    /// `xapp-`: Socket Mode.
    SlackAppToken,
    /// `xoxp-`: the owner. User events, reads, search, and approved posts as the owner.
    SlackUserToken,
    /// GitLab personal access token with `api` scope.
    GitlabToken,
}

impl SecretName {
    pub const ALL: [SecretName; 4] = [
        SecretName::SlackBotToken,
        SecretName::SlackAppToken,
        SecretName::SlackUserToken,
        SecretName::GitlabToken,
    ];

    /// The variable name in `.env`, same as v1.
    pub fn env_key(self) -> &'static str {
        match self {
            SecretName::SlackBotToken => "SLACK_BOT_TOKEN",
            SecretName::SlackAppToken => "SLACK_APP_TOKEN",
            SecretName::SlackUserToken => "SLACK_USER_TOKEN",
            SecretName::GitlabToken => "GITLAB_TOKEN",
        }
    }

    /// The Keychain account name.
    pub fn keychain_account(self) -> &'static str {
        match self {
            SecretName::SlackBotToken => "slack-bot-token",
            SecretName::SlackAppToken => "slack-app-token",
            SecretName::SlackUserToken => "slack-user-token",
            SecretName::GitlabToken => "gitlab-token",
        }
    }

    /// The prefix a valid value starts with, when the format has one.
    pub fn expected_prefix(self) -> Option<&'static str> {
        match self {
            SecretName::SlackBotToken => Some("xoxb-"),
            SecretName::SlackAppToken => Some("xapp-"),
            SecretName::SlackUserToken => Some("xoxp-"),
            SecretName::GitlabToken => None,
        }
    }
}

/// A secret value. Printing it shows only a placeholder.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    /// The raw value, for an Authorization header and nothing else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

/// All tokens, loaded once at startup. GitLab is optional so Slack-only setups work.
#[derive(Debug, Clone)]
pub struct Secrets {
    pub slack_bot: Secret,
    pub slack_app: Secret,
    pub slack_user: Secret,
    pub gitlab: Option<Secret>,
}

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    /// Required secrets that no source had.
    #[error("missing secrets: {}", .0.join(", "))]
    Missing(Vec<&'static str>),
    /// A value does not have the expected prefix.
    #[error("{0} does not look right: expected it to start with {1}")]
    Malformed(&'static str, &'static str),
    #[error("{path} is readable by other users; run chmod 600 on it")]
    EnvFileTooOpen { path: String },
    #[error("keychain: {0}")]
    Keychain(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// One place secrets can come from. Tests implement it with a map.
pub trait SecretSource {
    /// A short name for messages, for example "Keychain" or "/path/.env".
    fn describe(&self) -> String;

    /// The value, or `None` when this source does not have it.
    fn get(&self, name: SecretName) -> Result<Option<Secret>, SecretsError>;
}

/// The macOS Keychain. On other platforms every lookup returns `None`.
#[derive(Debug, Default)]
pub struct KeychainSource;

impl SecretSource for KeychainSource {
    fn describe(&self) -> String {
        "macOS Keychain".to_owned()
    }

    fn get(&self, name: SecretName) -> Result<Option<Secret>, SecretsError> {
        todo!()
    }
}

/// Values parsed from a `.env` file.
#[derive(Debug, Default)]
pub struct EnvFileSource {
    pub path: String,
    pub values: BTreeMap<String, String>,
}

impl EnvFileSource {
    /// Reads and parses the file. A missing file gives an empty source. A file readable by group
    /// or others is refused.
    pub fn read(path: &Path) -> Result<EnvFileSource, SecretsError> {
        todo!()
    }
}

impl SecretSource for EnvFileSource {
    fn describe(&self) -> String {
        self.path.clone()
    }

    fn get(&self, name: SecretName) -> Result<Option<Secret>, SecretsError> {
        Ok(self.values.get(name.env_key()).cloned().map(Secret))
    }
}

/// Parses `.env` text into a map, following the v1 rules in the module docs.
pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    todo!()
}

/// Looks up every secret in the sources, first hit wins, and checks prefixes. Reports every
/// missing required secret at once.
pub fn load(sources: &[&dyn SecretSource]) -> Result<Secrets, SecretsError> {
    todo!()
}

/// Stores a secret in the Keychain, for `standin install`. macOS only.
pub fn store_in_keychain(name: SecretName, value: &Secret) -> Result<(), SecretsError> {
    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_never_print_their_value() {
        let secret = Secret::new("xoxb-123");
        assert_eq!(format!("{secret:?}"), "Secret(***)");
        assert_eq!(format!("{secret}"), "***");
        assert_eq!(secret.expose(), "xoxb-123");
    }

    #[test]
    fn env_file_source_reads_its_map() {
        let mut values = BTreeMap::new();
        values.insert("GITLAB_TOKEN".to_owned(), "glpat-x".to_owned());
        let source = EnvFileSource {
            path: "/h/.env".into(),
            values,
        };
        assert_eq!(
            source.get(SecretName::GitlabToken).unwrap(),
            Some(Secret::new("glpat-x"))
        );
        assert_eq!(source.get(SecretName::SlackBotToken).unwrap(), None);
    }
}
