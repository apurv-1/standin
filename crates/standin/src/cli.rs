//! Command line: `standin <subcommand>`.
//!
//! Owner: the integrator. The subcommands are fixed by docs/design.md; their bodies are stubs until
//! integration.

use clap::{Parser, Subcommand};

/// Connects the Slack and GitLab messages addressed to you with Claude Code on your own machine.
#[derive(Debug, Parser)]
#[command(name = "standin", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Run the daemon in the foreground.
    Daemon,
    /// Run the read-only MCP bridge for a research lane run. Started by Claude, not by people.
    #[command(name = "mcp-read")]
    McpRead,
    /// Check the setup: config, secrets, Slack scopes, GitLab token, the claude CLI, and power.
    Doctor,
    /// Show queue, running work, pending cards, and today's usage.
    Status,
    /// Stop all new runs and actions.
    Pause,
    /// Undo `pause`.
    Resume,
    /// Register the daemon as a login item and write a config template.
    Install,
    /// Remove the login item. Leaves config and state in place.
    Uninstall,
}

/// Runs one subcommand. Until integration every subcommand reports that it is not built yet,
/// instead of reaching a `todo!()` in a module stub.
pub async fn run(cli: Cli) -> anyhow::Result<()> {
    anyhow::bail!(
        "`{:?}` is not built yet; v1 still runs with `npm start`",
        cli.command
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommands_parse() {
        let cli = Cli::try_parse_from(["standin", "mcp-read"]).unwrap();
        assert_eq!(cli.command, Command::McpRead);
        let cli = Cli::try_parse_from(["standin", "doctor"]).unwrap();
        assert_eq!(cli.command, Command::Doctor);
        assert!(Cli::try_parse_from(["standin", "nope"]).is_err());
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
