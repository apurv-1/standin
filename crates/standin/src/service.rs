//! `standin install` and `standin uninstall`: the macOS LaunchAgent that starts the daemon at login.
//!
//! The agent runs `standin daemon` from the binary that ran `install`, restarts it when it exits
//! with a failure, and writes its output to the log directory. It carries `PATH` and, when set,
//! `STANDIN_HOME` and `STANDIN_CLAUDE_BIN` from the install shell, because launchd starts agents
//! with a bare environment in which `claude` would not be found.

use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::config::Paths;

/// The LaunchAgent label.
pub const LABEL: &str = "dev.standin.daemon";

/// How long `install` waits for a running agent to exit after `bootout`. launchd sends SIGKILL
/// 20 seconds after SIGTERM by default, so the old daemon is gone well before this.
const BOOTOUT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Variables copied from the install environment into the agent.
const CARRIED_ENV: &[&str] = &[
    crate::config::HOME_ENV,
    crate::harness::claude::BIN_ENV,
    "PATH",
];

/// Where the agent's plist lives for the user with home directory `home`.
pub fn plist_path(user_home: &Path) -> PathBuf {
    user_home
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The plist text.
pub fn plist(exe: &Path, log_file: &Path, env: &[(String, String)]) -> String {
    let mut vars = String::new();
    for (key, value) in env {
        vars.push_str(&format!(
            "    <key>{}</key>\n    <string>{}</string>\n",
            escape_xml(key),
            escape_xml(value)
        ));
    }
    let exe = escape_xml(&exe.to_string_lossy());
    let log = escape_xml(&log_file.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>daemon</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
{vars}  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn user_home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// The numeric user id, read from the home directory's owner, for `launchctl` domains.
fn user_id(home: &Path) -> anyhow::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(home)
        .with_context(|| format!("could not read {}", home.display()))?
        .uid())
}

fn launchctl(args: &[&str]) -> anyhow::Result<std::process::Output> {
    std::process::Command::new("launchctl")
        .args(args)
        .output()
        .context("could not run launchctl")
}

/// Writes a config template when there is none, then registers and starts the LaunchAgent.
/// Returns what was done, for the person who ran it.
pub fn install(paths: &Paths) -> anyhow::Result<Vec<String>> {
    let mut done = Vec::new();
    paths.ensure_dirs()?;
    if !paths.config_file.exists() {
        write_private(&paths.config_file, crate::config::example_toml())?;
        done.push(format!(
            "Wrote a config template to {}. Fill in your ids before the daemon can start.",
            paths.config_file.display()
        ));
    }
    if !cfg!(target_os = "macos") {
        done.push(
            "Login items are macOS only. Run `standin daemon` under your own service manager."
                .into(),
        );
        return Ok(done);
    }
    let home = user_home()?;
    let exe = std::env::current_exe().context("could not find the standin binary")?;
    let env: Vec<(String, String)> = CARRIED_ENV
        .iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| ((*key).to_owned(), v))
        })
        .collect();
    let plist_file = plist_path(&home);
    if let Some(dir) = plist_file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log_file = paths.log_dir.join("daemon.log");
    std::fs::write(&plist_file, plist(&exe, &log_file, &env))
        .with_context(|| format!("could not write {}", plist_file.display()))?;
    done.push(format!("Wrote {}.", plist_file.display()));

    let domain = format!("gui/{}", user_id(&home)?);
    // A loaded agent must be booted out before it can be bootstrapped again with a new plist.
    // bootout returns before a slow daemon has exited, and bootstrap fails while launchd still
    // holds the label, so wait until `launchctl print` no longer finds it.
    let target = format!("{domain}/{LABEL}");
    let booted_out = launchctl(&["bootout", &target]).is_ok_and(|out| out.status.success());
    if booted_out {
        let gone = wait_until(BOOTOUT_WAIT, std::time::Duration::from_millis(200), || {
            launchctl(&["print", &target]).is_ok_and(|out| !out.status.success())
        });
        if !gone {
            anyhow::bail!(
                "the running {LABEL} agent did not stop within {} seconds; run `standin install` \
                 again",
                BOOTOUT_WAIT.as_secs()
            );
        }
    }
    let out = launchctl(&["bootstrap", &domain, &plist_file.to_string_lossy()])?;
    if !out.status.success() {
        anyhow::bail!(
            "launchctl bootstrap failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    done.push(format!(
        "Started the daemon as {LABEL}. It starts again at every login. Logs: {}",
        log_file.display()
    ));
    Ok(done)
}

/// Stops and removes the LaunchAgent. Leaves config and state in place.
pub fn uninstall() -> anyhow::Result<Vec<String>> {
    if !cfg!(target_os = "macos") {
        return Ok(vec![
            "Nothing to remove: login items are macOS only.".into(),
        ]);
    }
    let home = user_home()?;
    let mut done = Vec::new();
    let domain = format!("gui/{}", user_id(&home)?);
    let out = launchctl(&["bootout", &format!("{domain}/{LABEL}")])?;
    if out.status.success() {
        done.push("Stopped the daemon.".to_owned());
    }
    let plist_file = plist_path(&home);
    match std::fs::remove_file(&plist_file) {
        Ok(()) => done.push(format!("Removed {}.", plist_file.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).context("could not remove the plist"),
    }
    if done.is_empty() {
        done.push("standin was not installed as a login item.".into());
    }
    done.push("Config and state were left in place.".into());
    Ok(done)
}

/// Calls `done` every `interval` until it returns true or `timeout` passes. Returns whether it did.
fn wait_until(
    timeout: std::time::Duration,
    interval: std::time::Duration,
    mut done: impl FnMut() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(interval);
    }
}

fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("could not create {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_runs_the_daemon_with_the_carried_environment() {
        let text = plist(
            Path::new("/Applications/Standin.app/Contents/MacOS/standin"),
            Path::new("/h/state/logs/daemon.log"),
            &[("PATH".into(), "/usr/bin:/a&b".into())],
        );
        assert!(text.contains("<string>dev.standin.daemon</string>"));
        assert!(text.contains("<string>daemon</string>"));
        assert!(text.contains("<string>/usr/bin:/a&amp;b</string>"));
        assert!(text.contains("<key>SuccessfulExit</key>"));
        assert!(text.contains("/h/state/logs/daemon.log"));
    }

    #[test]
    fn the_plist_lives_in_launch_agents() {
        assert_eq!(
            plist_path(Path::new("/Users/me")),
            PathBuf::from("/Users/me/Library/LaunchAgents/dev.standin.daemon.plist")
        );
    }

    #[test]
    fn install_waits_for_the_old_agent_to_go() {
        use std::time::Duration;
        let mut polls = 0;
        assert!(wait_until(Duration::from_secs(5), Duration::ZERO, || {
            polls += 1;
            polls == 3
        }));
        assert_eq!(polls, 3);
        assert!(!wait_until(
            Duration::from_millis(30),
            Duration::from_millis(5),
            || false
        ));
    }

    #[test]
    fn templates_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_private(&path, "a").unwrap();
        assert!(write_private(&path, "b").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a");
    }
}
