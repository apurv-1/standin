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
//! - The `.env` file must not be readable by group or others; `EnvFileSource::read` refuses it
//!   otherwise.
//! - Error text that might carry a token, such as a message from another library, goes through
//!   `redact` first. Problem lines name the variable and never include its value.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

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

    /// What a valid value looks like, for error messages.
    pub fn shape_hint(self) -> &'static str {
        match self {
            SecretName::SlackBotToken => {
                "expected a value that starts with xoxb- and has no spaces"
            }
            SecretName::SlackAppToken => {
                "expected a value that starts with xapp- and has no spaces"
            }
            SecretName::SlackUserToken => {
                "expected a value that starts with xoxp- and has no spaces"
            }
            SecretName::GitlabToken => "expected a non-empty value without spaces",
        }
    }

    /// True when standin cannot start without it. GitLab is optional so Slack-only setups work.
    pub fn required(self) -> bool {
        self != SecretName::GitlabToken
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

impl Secrets {
    /// Replaces every loaded secret value in `text` with `***`, then applies `redact`.
    /// Use it on any outside error text before logging it.
    pub fn scrub(&self, text: &str) -> String {
        let mut text = text.to_owned();
        let values = [
            Some(&self.slack_bot),
            Some(&self.slack_app),
            Some(&self.slack_user),
            self.gitlab.as_ref(),
        ];
        for secret in values.into_iter().flatten() {
            if !secret.expose().is_empty() {
                text = text.replace(secret.expose(), "***");
            }
        }
        redact(&text)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    /// Required secrets that no source had.
    #[error("missing secrets: {}; {}", .0.join(", "), store_hint(.0))]
    Missing(Vec<&'static str>),
    /// A value does not have the expected shape. The second field says what was expected.
    #[error("{0} does not look right: {1}")]
    Malformed(&'static str, &'static str),
    /// Several problems at once, one line each. Lines name variables, never values.
    #[error("secrets have {} problem(s):\n  - {}", .0.len(), .0.join("\n  - "))]
    Invalid(Vec<String>),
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
        keychain::get(name)
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    use security_framework::passwords::{get_generic_password, set_generic_password};

    use super::{KEYCHAIN_SERVICE, Secret, SecretName, SecretsError, redact};

    /// `errSecItemNotFound`: the Keychain has no such item.
    const ITEM_NOT_FOUND: i32 = -25300;

    fn error(name: SecretName, error: security_framework::base::Error) -> SecretsError {
        // The message comes from the Security framework and names the failure, not the value.
        // It still goes through redact so nothing token-shaped can reach a log.
        SecretsError::Keychain(redact(&format!(
            "{}: {} (code {})",
            name.keychain_account(),
            error,
            error.code()
        )))
    }

    pub fn get(name: SecretName) -> Result<Option<Secret>, SecretsError> {
        match get_generic_password(KEYCHAIN_SERVICE, name.keychain_account()) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(value) => Ok(Some(Secret::new(value.trim()))),
                Err(_) => Err(SecretsError::Keychain(format!(
                    "{}: the stored value is not UTF-8 text",
                    name.keychain_account()
                ))),
            },
            Err(e) if e.code() == ITEM_NOT_FOUND => Ok(None),
            Err(e) => Err(error(name, e)),
        }
    }

    pub fn set(name: SecretName, value: &Secret) -> Result<(), SecretsError> {
        set_generic_password(
            KEYCHAIN_SERVICE,
            name.keychain_account(),
            value.expose().as_bytes(),
        )
        .map_err(|e| error(name, e))
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    use super::{Secret, SecretName, SecretsError};

    pub fn get(_name: SecretName) -> Result<Option<Secret>, SecretsError> {
        Ok(None)
    }

    pub fn set(_name: SecretName, _value: &Secret) -> Result<(), SecretsError> {
        Err(SecretsError::Keychain(
            "the Keychain exists only on macOS; put secrets in the .env file instead".to_owned(),
        ))
    }
}

/// Values parsed from a `.env` file.
#[derive(Default)]
pub struct EnvFileSource {
    pub path: String,
    pub values: BTreeMap<String, String>,
}

impl fmt::Debug for EnvFileSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The map holds token values, so only the keys are shown.
        f.debug_struct("EnvFileSource")
            .field("path", &self.path)
            .field("keys", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl EnvFileSource {
    /// Reads and parses the file. A missing file gives an empty source. A file readable by group
    /// or others is refused.
    pub fn read(path: &Path) -> Result<EnvFileSource, SecretsError> {
        let display = path.display().to_string();
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(EnvFileSource {
                    path: display,
                    values: BTreeMap::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(SecretsError::EnvFileTooOpen { path: display });
            }
        }
        #[cfg(not(unix))]
        let _ = metadata;
        let text = std::fs::read_to_string(path)?;
        Ok(EnvFileSource {
            path: display,
            values: parse_env(&text),
        })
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

static ENV_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$").expect("constant regex")
});

/// Parses `.env` text into a map, following the v1 rules in the module docs.
pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(captures) = ENV_LINE.captures(line) else {
            continue;
        };
        let key = captures[1].to_owned();
        let mut value = &captures[2];
        if value.len() >= 2 {
            for quote in ['"', '\''] {
                if value.starts_with(quote) && value.ends_with(quote) {
                    value = &value[1..value.len() - 1];
                    break;
                }
            }
        }
        values.insert(key, value.to_owned());
    }
    values
}

/// Checks the shape of one value: not empty, no whitespace, and the expected prefix.
pub fn check(name: SecretName, value: &Secret) -> Result<(), SecretsError> {
    let raw = value.expose();
    let prefix_ok = name
        .expected_prefix()
        .is_none_or(|prefix| raw.starts_with(prefix) && raw.len() > prefix.len());
    let shape_ok = !raw.is_empty() && !raw.chars().any(|c| c.is_whitespace() || c.is_control());
    if prefix_ok && shape_ok {
        Ok(())
    } else {
        Err(SecretsError::Malformed(name.env_key(), name.shape_hint()))
    }
}

/// Looks up every secret in the sources, first hit wins, and checks prefixes. Reports every
/// missing required secret at once.
///
/// A source that fails, for example a locked Keychain, does not stop the search: the next source
/// is tried, and the failure is reported only when no source had the secret.
pub fn load(sources: &[&dyn SecretSource]) -> Result<Secrets, SecretsError> {
    let mut found: BTreeMap<SecretName, Secret> = BTreeMap::new();
    let mut missing = Vec::new();
    let mut problems = Vec::new();

    for name in SecretName::ALL {
        let mut failures = Vec::new();
        let mut value = None;
        for source in sources {
            match source.get(name) {
                Ok(Some(secret)) if !secret.expose().trim().is_empty() => {
                    value = Some(Secret::new(secret.expose().trim()));
                    break;
                }
                Ok(_) => {}
                Err(error) => failures.push(format!(
                    "{} failed: {}",
                    source.describe(),
                    redact(&error.to_string())
                )),
            }
        }
        match value {
            Some(secret) => match check(name, &secret) {
                Ok(()) => {
                    found.insert(name, secret);
                }
                Err(error) => problems.push(error.to_string()),
            },
            None if failures.is_empty() => {
                if name.required() {
                    missing.push(name.env_key());
                }
            }
            None => {
                // Reported even for the optional GitLab token, so a failed read never looks like
                // "GitLab is off".
                problems.push(format!(
                    "{} could not be read ({})",
                    name.env_key(),
                    failures.join("; ")
                ));
            }
        }
    }

    if problems.is_empty() && !missing.is_empty() {
        return Err(SecretsError::Missing(missing));
    }
    if !missing.is_empty() {
        problems.insert(
            0,
            format!("missing: {}; {}", missing.join(", "), store_hint(&missing)),
        );
    }
    if !problems.is_empty() {
        return Err(SecretsError::Invalid(problems));
    }

    let mut take = |name| found.remove(&name);
    match (
        take(SecretName::SlackBotToken),
        take(SecretName::SlackAppToken),
        take(SecretName::SlackUserToken),
    ) {
        (Some(slack_bot), Some(slack_app), Some(slack_user)) => Ok(Secrets {
            slack_bot,
            slack_app,
            slack_user,
            gitlab: take(SecretName::GitlabToken),
        }),
        // Unreachable: every required secret was either found or reported above.
        _ => Err(SecretsError::Missing(
            SecretName::ALL
                .iter()
                .filter(|name| name.required())
                .map(|name| name.env_key())
                .collect(),
        )),
    }
}

/// How to store the secrets named by their `.env` keys: the Keychain command from the README for
/// each, then the `.env` fallback.
fn store_hint(env_keys: &[&str]) -> String {
    let commands: Vec<String> = SecretName::ALL
        .iter()
        .filter(|name| env_keys.contains(&name.env_key()))
        .map(|name| {
            format!(
                "`security add-generic-password -s {KEYCHAIN_SERVICE} -a {} -w`",
                name.keychain_account()
            )
        })
        .collect();
    format!(
        "store each in the macOS Keychain with {} in Terminal, or put them in the .env file in \
         the standin home",
        commands.join(" and ")
    )
}

/// Loads secrets the way the daemon does: the Keychain first, then `.env` in the home directory.
pub fn load_default(env_file: &Path) -> Result<Secrets, SecretsError> {
    let keychain = KeychainSource;
    let env = EnvFileSource::read(env_file)?;
    load(&[&keychain, &env])
}

/// Stores a secret in the Keychain. macOS only.
/// The value is checked first, so a pasted value with the wrong prefix is never stored.
pub fn store_in_keychain(name: SecretName, value: &Secret) -> Result<(), SecretsError> {
    check(name, value)?;
    keychain::set(name, value)
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        \b(xox[a-z]|xapp|glpat|gldt|glrt|glptt|glcbt|glimt|glagent|glsoat|gloas|glffct)-[A-Za-z0-9_.\-]+
        ",
    )
    .expect("constant regex")
});

static AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(bearer|private-token:?)\s+[A-Za-z0-9_.\-]+").expect("constant regex")
});

/// True when `text` contains something shaped like a Slack or GitLab token.
pub fn looks_like_token(text: &str) -> bool {
    TOKEN.is_match(text)
}

/// Replaces anything shaped like a Slack or GitLab token, or an Authorization header value, with
/// its prefix and `***`. Use it on error text from other libraries before logging it.
pub fn redact(text: &str) -> String {
    let text = TOKEN.replace_all(text, "$1-***");
    AUTH_HEADER.replace_all(&text, "$1 ***").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source backed by a map, with an optional failure for every lookup.
    struct MapSource {
        values: BTreeMap<SecretName, &'static str>,
        fail: bool,
    }

    impl MapSource {
        fn new(pairs: &[(SecretName, &'static str)]) -> MapSource {
            MapSource {
                values: pairs.iter().copied().collect(),
                fail: false,
            }
        }

        fn failing() -> MapSource {
            MapSource {
                values: BTreeMap::new(),
                fail: true,
            }
        }
    }

    impl SecretSource for MapSource {
        fn describe(&self) -> String {
            "map".to_owned()
        }

        fn get(&self, name: SecretName) -> Result<Option<Secret>, SecretsError> {
            if self.fail {
                return Err(SecretsError::Keychain(
                    "locked, last value was xoxb-leaked-123".to_owned(),
                ));
            }
            Ok(self.values.get(&name).map(|v| Secret::new(*v)))
        }
    }

    fn slack_only() -> MapSource {
        MapSource::new(&[
            (SecretName::SlackBotToken, "xoxb-1"),
            (SecretName::SlackAppToken, "xapp-1"),
            (SecretName::SlackUserToken, "xoxp-1"),
        ])
    }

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
        assert!(!format!("{source:?}").contains("glpat-x"));
    }

    #[test]
    fn parse_env_follows_v1() {
        let text = "\
# comment
SLACK_BOT_TOKEN=xoxb-plain
export SLACK_APP_TOKEN = \"xapp-quoted\"
  SLACK_USER_TOKEN='xoxp-single'
GITLAB_TOKEN=\"mismatched'
not a line
1BAD=x
EMPTY=
\r
";
        let values = parse_env(text);
        assert_eq!(values["SLACK_BOT_TOKEN"], "xoxb-plain");
        assert_eq!(values["SLACK_APP_TOKEN"], "xapp-quoted");
        assert_eq!(values["SLACK_USER_TOKEN"], "xoxp-single");
        assert_eq!(values["GITLAB_TOKEN"], "\"mismatched'");
        assert_eq!(values["EMPTY"], "");
        assert!(!values.contains_key("1BAD"));
        assert_eq!(values.len(), 5);
    }

    #[test]
    fn parse_env_handles_crlf_and_lone_quotes() {
        let values = parse_env("A=\"\r\nB=x\r\n");
        assert_eq!(values["A"], "\"");
        assert_eq!(values["B"], "x");
    }

    #[test]
    fn first_source_wins_and_gitlab_is_optional() {
        let first = MapSource::new(&[(SecretName::SlackBotToken, "xoxb-first")]);
        let second = slack_only();
        let secrets = load(&[&first, &second]).unwrap();
        assert_eq!(secrets.slack_bot.expose(), "xoxb-first");
        assert_eq!(secrets.slack_app.expose(), "xapp-1");
        assert_eq!(secrets.gitlab, None);
    }

    #[test]
    fn values_are_trimmed_and_empty_values_fall_through() {
        let first = MapSource::new(&[(SecretName::SlackBotToken, "   ")]);
        let second = MapSource::new(&[
            (SecretName::SlackBotToken, " xoxb-2 "),
            (SecretName::SlackAppToken, "xapp-1"),
            (SecretName::SlackUserToken, "xoxp-1"),
            (SecretName::GitlabToken, "glpat-abc"),
        ]);
        let secrets = load(&[&first, &second]).unwrap();
        assert_eq!(secrets.slack_bot.expose(), "xoxb-2");
        assert_eq!(secrets.gitlab.unwrap().expose(), "glpat-abc");
    }

    #[test]
    fn every_missing_secret_is_listed() {
        let empty = MapSource::new(&[]);
        match load(&[&empty]) {
            Err(SecretsError::Missing(names)) => assert_eq!(
                names,
                ["SLACK_BOT_TOKEN", "SLACK_APP_TOKEN", "SLACK_USER_TOKEN"]
            ),
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_secret_names_the_keychain_command_that_stores_it() {
        let empty = MapSource::new(&[]);
        let text = load(&[&empty]).unwrap_err().to_string();
        for account in ["slack-bot-token", "slack-app-token", "slack-user-token"] {
            let command = format!("`security add-generic-password -s standin -a {account} -w`");
            assert!(text.contains(&command), "{text}");
        }
        assert!(!text.contains("gitlab-token"), "{text}");
        assert!(!text.contains("standin install"), "{text}");
    }

    #[test]
    fn malformed_and_missing_are_reported_together_without_values() {
        let source = MapSource::new(&[
            (SecretName::SlackBotToken, "xoxp-wrong-kind"),
            (SecretName::SlackUserToken, "xoxp-ok"),
            (SecretName::GitlabToken, "glpat with space"),
        ]);
        let error = load(&[&source]).unwrap_err();
        let text = error.to_string();
        let SecretsError::Invalid(lines) = &error else {
            panic!("expected Invalid, got {error:?}");
        };
        assert_eq!(
            lines,
            &[
                "missing: SLACK_APP_TOKEN; store each in the macOS Keychain with `security \
                 add-generic-password -s standin -a slack-app-token -w` in Terminal, or put them \
                 in the .env file in the standin home",
                "SLACK_BOT_TOKEN does not look right: expected a value that starts with xoxb- and has no spaces",
                "GITLAB_TOKEN does not look right: expected a non-empty value without spaces",
            ]
        );
        assert!(
            !text.contains("wrong-kind") && !text.contains("with space"),
            "{text}"
        );
    }

    #[test]
    fn a_failing_source_falls_through_to_the_next() {
        let broken = MapSource::failing();
        let good = MapSource::new(&[
            (SecretName::SlackBotToken, "xoxb-1"),
            (SecretName::SlackAppToken, "xapp-1"),
            (SecretName::SlackUserToken, "xoxp-1"),
            (SecretName::GitlabToken, "glpat-1"),
        ]);
        let secrets = load(&[&broken, &good]).unwrap();
        assert_eq!(secrets.gitlab, Some(Secret::new("glpat-1")));
    }

    #[test]
    fn a_failed_read_of_the_optional_gitlab_token_is_not_silent() {
        // Without this, a broken Keychain would quietly turn GitLab off.
        let broken = MapSource::failing();
        let good = slack_only();
        let error = load(&[&broken, &good]).unwrap_err();
        assert!(error.to_string().contains("GITLAB_TOKEN could not be read"));
    }

    #[test]
    fn a_failing_source_is_reported_redacted_when_nothing_else_has_the_secret() {
        let broken = MapSource::failing();
        let error = load(&[&broken]).unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("SLACK_BOT_TOKEN could not be read (map failed"),
            "{text}"
        );
        assert!(text.contains("GITLAB_TOKEN could not be read"), "{text}");
        assert!(!text.contains("leaked-123"), "{text}");
    }

    #[test]
    fn check_refuses_bare_prefixes_and_whitespace() {
        assert!(check(SecretName::SlackBotToken, &Secret::new("xoxb-")).is_err());
        assert!(check(SecretName::SlackBotToken, &Secret::new("xoxb-a\nb")).is_err());
        assert!(check(SecretName::GitlabToken, &Secret::new("")).is_err());
        assert!(check(SecretName::GitlabToken, &Secret::new("glpat-1")).is_ok());
    }

    #[test]
    fn store_refuses_a_malformed_value_before_touching_the_keychain() {
        let error =
            store_in_keychain(SecretName::SlackAppToken, &Secret::new("xoxb-1")).unwrap_err();
        assert!(matches!(
            error,
            SecretsError::Malformed("SLACK_APP_TOKEN", _)
        ));
    }

    #[test]
    fn redact_hides_tokens_and_auth_headers() {
        let text = "failed with xoxb-123-abc and glpat-ZZZ_9.x, Authorization: Bearer abc.def, \
                    PRIVATE-TOKEN: qwerty, xapp-1-A";
        let redacted = redact(text);
        assert_eq!(
            redacted,
            "failed with xoxb-*** and glpat-***, Authorization: Bearer ***, \
             PRIVATE-TOKEN: ***, xapp-***"
        );
        assert!(looks_like_token("xoxp-1"));
        assert!(!looks_like_token("claude-opus-5-5"));
        assert!(!looks_like_token("mygroup/xoxb"));
    }

    #[test]
    fn scrub_hides_loaded_values_of_any_shape() {
        let secrets = Secrets {
            slack_bot: Secret::new("xoxb-1"),
            slack_app: Secret::new("xapp-1"),
            slack_user: Secret::new("xoxp-1"),
            gitlab: Some(Secret::new("plain-gitlab-value")),
        };
        assert_eq!(
            secrets.scrub("got plain-gitlab-value and xoxb-1"),
            "got *** and ***"
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_file_read_rules() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");

        let missing = EnvFileSource::read(&path).unwrap();
        assert!(missing.values.is_empty());

        std::fs::write(&path, "SLACK_BOT_TOKEN=xoxb-9\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            EnvFileSource::read(&path),
            Err(SecretsError::EnvFileTooOpen { .. })
        ));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let source = EnvFileSource::read(&path).unwrap();
        assert_eq!(
            source.get(SecretName::SlackBotToken).unwrap(),
            Some(Secret::new("xoxb-9"))
        );
        assert_eq!(source.describe(), path.display().to_string());
    }

    #[test]
    fn names_are_stable() {
        let keys: Vec<_> = SecretName::ALL.iter().map(|n| n.env_key()).collect();
        assert_eq!(
            keys,
            [
                "SLACK_BOT_TOKEN",
                "SLACK_APP_TOKEN",
                "SLACK_USER_TOKEN",
                "GITLAB_TOKEN"
            ]
        );
        assert!(
            SecretName::ALL
                .iter()
                .all(|n| n.keychain_account().ends_with("-token"))
        );
        assert!(!SecretName::GitlabToken.required());
    }
}
