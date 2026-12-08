# standin

standin is a software factory for one engineer, running on your own Mac.

Today an engineer sits in the middle of the work.
Tasks, alerts, bug reports and Slack pings all land on them, they work the code with its tests, lint and scripts, and then they take it through review and release.
In a software factory the AI sits in that middle seat instead.
The inputs go to the AI, and the AI does the work in the code environment.
You move outside the loop: you instruct the AI, you approve what goes out in your name, and you run the factory through its config, its policy, its budget and its audit log.

standin builds that loop on top of the Claude Code you already have.
When someone mentions you, asks for your review, comments on your merge request, or your pipeline fails, standin reads the context and runs your Claude headlessly to research and prepare the work.
It brings the result back to you in a Slack DM.
Anything said or done in your name waits for your tap, unless you asked for it yourself and policy allows it.

It is one small Rust daemon plus a menu bar app.
It uses the `claude` CLI you already have, with its login, its subscription quota, its connectors and its subagents.
It never calls a model API directly, and it needs no server and no public URL.

## The factory

![The software factory: the AI sits between the inputs and the code, and the dev stands outside the box](docs/software-factory.png)

In standin, the AI is your Claude, the arrow from Dev to AI is your DM with the bot, and the arrow from Dev to the whole box is the config, the policy, the caps and `pause`.
The drawing shows GitHub, and standin works with GitLab today.

Here is what standin covers today, and what it does not cover yet.

- Inputs.
  standin takes Slack mentions and DMs, GitLab todos, review requests, comments on your MRs, and failed pipelines on your MRs.
  A task queue such as Jira, production alerts, and bug reports are not sources yet.
- The AI and the code.
  Your own requests run as a full Claude session in a fresh git worktree, with shell, edits and subagents inside a sandbox.
  It can prepare a fix and propose a push to a `standin/*` branch or a new MR.
  It does not yet loop on its own until tests, lint and CI pass.
- Review.
  standin drafts review comments, replies to review threads and MR approvals, and each one waits for your tap.
- Release.
  Merging is always refused, so nothing ships without you.

The gate on release is deliberate.
standin reads text written by other people, and some of that text will try to steer an AI.
Its safety rests on two rules.
No run that reads other people's text can also write as you, and anything said in your name waits for your tap.
The [security model](#security-model) explains how that works.
Moving more of the work inside the factory, for example letting low-risk changes merge once CI is green, would be a policy decision for each kind of action, not the removal of those rules.

## Who it is for

standin is for one person who gets a steady stream of Slack mentions, review requests and MR comments, and who already uses Claude Code.
It works for one owner, and only the owner can instruct it.
It is not a team chat bot.

Nothing about one company or one person is hard-coded.
Every source, model, limit and policy comes from the config file.

## How it works

```
Slack socket (events) --+
Slack search (sweep)  --+--> intake --> filter --> conversation --+-- owner lane:    full Claude session --+
GitLab todos (poll)   --+              and group   and session    +-- research lane: read-only session ----+
                                                                                                           |
          Slack / GitLab <-- executor <-- policy <-- proposals <-------------------------------------------+
                                            |
                                            +-- "ask": a card with Approve, Edit, Reject in your DM
```

1. Slack events arrive over a Socket Mode websocket, so a mention reaches standin within a second.
   A search sweep every 30 minutes catches anything missed while the Mac was asleep.
   GitLab cannot push to a laptop, so standin polls your GitLab todos and your open MRs every 10 minutes.
2. standin keeps only what is addressed to you: your DMs to the bot, mentions of you or of your user groups, and GitLab todos and activity on your MRs.
   Messages in one Slack thread or one MR form a conversation, and each conversation keeps one Claude session that later messages resume.
3. Your own requests, sent in the DM with the bot, run in the owner lane.
   That is a full Claude session with your normal setup, in a sandbox that can write only inside its working directory.
   Everyone else's messages run in the research lane, a read-only session whose only tools are a few Slack and GitLab reads served by standin itself.
4. Every run returns proposals: a reply, a comment, an approval, a push or a new MR.
   The policy decides for each one whether it runs now, waits for your tap, or is refused.
5. The executor is plain code.
   It re-reads live state right before acting, and refuses when the MR moved or someone already answered.

The full design is in [docs/design.md](docs/design.md).

## What waits for you

| Action | Default |
| --- | --- |
| Answer you in the DM with the bot | runs on its own |
| Reply in a Slack thread or post a message as you | asks, and config cannot change it |
| GitLab comment or thread reply | asks |
| Approve an MR | asks |
| Push to a `standin/*` branch for your own request | asks, `auto` allowed in config |
| Push to a branch other people review | asks, with a diff card |
| Open an MR | asks |
| Merge, delete, force-push, change settings | refused |

"Asks" means a card in your DM with the bot, with the exact final text, the destination, who asked, and the sources behind each claim.
The buttons are Approve, Edit, Reject, and Answer when the run had open questions.
Only a tap approves.
A typed reply starts a short follow-up and produces a new version of the card.

The DM with the bot also takes commands: `pause`, `resume`, `status`, `budget` and `log`.
Reply "do it" to move research lane work into the owner lane.

## Install

You need macOS 13 or newer, the [Claude Code](https://claude.com/claude-code) CLI logged in, and `git`.

### From the DMG

1. Download `Standin.dmg` from the releases page, open it, and drag Standin to Applications.
2. The app is signed ad hoc and not notarized, so macOS blocks the first launch.
   Right-click Standin in Applications and choose Open, or allow it in System Settings, Privacy and Security.
3. A Standin item appears in the menu bar.
   It has no Dock icon and no window.

### From source

You need Rust 1.89 or newer and Xcode or the Command Line Tools.

```bash
./scripts/make-dmg.sh
```

The script builds the daemon and the app in release mode, assembles `dist/Standin.app`, signs it ad hoc, and writes `dist/Standin.dmg`.

To run only the daemon, without the app:

```bash
cargo install --path crates/standin
standin install
```

`standin install` writes a config template and registers the daemon as a LaunchAgent.
Use either `standin install` or the app's Start at Login switch, not both.
`standin uninstall` removes the LaunchAgent.

On Linux, run `standin daemon` under your own service manager.
The menu bar app and the Keychain are macOS only.

## Set up

### 1. Create the Slack app

1. Open https://api.slack.com/apps, choose Create New App, then From a manifest.
2. Pick your workspace and paste [slack-app-manifest.yaml](slack-app-manifest.yaml).
   The comments in that file explain every scope and event.
3. Install the app while signed in as yourself.
   Your workspace may require admin approval for this step.
4. Collect three tokens:
   - the bot token (`xoxb-`) from OAuth and Permissions,
   - the user token (`xoxp-`) from the same page, which standin uses to read Slack and to post the replies you approved,
   - the app token (`xapp-`) from Basic Information, App-Level Tokens, with the `connections:write` scope.

If you change scopes or events later, reinstall the app and copy the new user token, because Slack issues a new one.

For GitLab, create a personal access token with the `api` scope.
GitLab is optional: set `gitlab.host = ""` for a Slack-only setup.

### 2. Store the tokens

Tokens never go in the config file.
standin reads them from the macOS Keychain, as generic passwords with the service `standin`:

```bash
security add-generic-password -s standin -a slack-bot-token -w
security add-generic-password -s standin -a slack-app-token -w
security add-generic-password -s standin -a slack-user-token -w
security add-generic-password -s standin -a gitlab-token -w
```

Each command prompts for the value, so it stays out of your shell history.
The first time the daemon reads a token, macOS asks whether `standin` may use it.
Choose Always Allow.

The fallback is a `.env` file next to `config.toml`, with `SLACK_BOT_TOKEN`, `SLACK_APP_TOKEN`, `SLACK_USER_TOKEN` and `GITLAB_TOKEN`.
standin refuses to read it unless only you can read it (`chmod 600`).

### 3. Configure

Config lives in `~/Library/Application Support/Standin/config.toml`, or in the folder named by `STANDIN_HOME`.
Choose Open Config Folder in the menu: it creates the folder and an annotated `config.toml` there when there is none yet.

Only `[owner]` is required: your Slack member ID and workspace ID.
Every other key has a default, and [config.example.toml](config.example.toml) explains each one.
The main ones are:

- `slack.group_ids`: user groups whose mentions count as mentions of you.
- `gitlab.host` and `gitlab.projects`: the GitLab host, and the project path prefixes standin may act on.
- `trust.people`: people whose requests get a higher priority, though they still never instruct standin.
- `models.owner` and `models.research`: the model and effort for each lane, by default `claude-opus-5-5` with `medium` effort.
- `limits`: parallel runs, the spend cap per run and per session, and the daily caps on spend and runs.
- `policy`: changes to the defaults above.
  A change can only make an action stricter, except `push_standin_branch`, which may be set to `auto`.
- `power.keep_awake`: whether to keep the Mac from idling into sleep while it is on power.
- `claude_bin`: the full path of the `claude` CLI, when it is not in `~/.local/bin`, `~/.claude/local`, `/opt/homebrew/bin` or `/usr/local/bin`.
  The daemon that Start at Login runs does not see your shell's PATH, so set this when you installed Claude Code under nvm, volta or asdf.
  `command -v claude` in Terminal prints the path.

An unknown key is an error, so a typo never falls back to a default silently.

### 4. Check and start

Choose Run Doctor in the menu, or run `standin doctor`.
It checks the config, the tokens and their Slack scopes, the Socket Mode connection, GitLab, the `claude` CLI and power settings, without making any model call.
While the daemon runs, doctor checks the app token but does not open a second Socket Mode connection, so it cannot take a card tap meant for the daemon.

Then turn on Start at Login in the menu.
That registers the daemon bundled inside the app as a login item, starts it now, and starts it again at every login.
macOS may ask you to allow it in System Settings, Login Items.

## The menu bar app

The menu shows whether standin is running or paused, the number of cards waiting for you, the queue, and the runs and spend of the last 24 hours.
It has Pause and Resume, Open Log, Open Config Folder, Run Doctor, and the Start at Login switch.
It reads the status by running `standin status --json` every 30 seconds, and starts the daemon when that shows it stopped.

Quitting the app stops the daemon, and opening the app starts it again.
While the app is open, it starts the daemon again whenever it finds it stopped.
At login the daemon starts on its own, without the app.
Turning off Start at Login stops the daemon and keeps it from starting at login.
A daemon installed with `standin install` is separate, and the app never starts or stops it.

The command line offers the same: `standin status`, `standin pause`, `standin resume` and `standin doctor`.
The binary is at `/Applications/Standin.app/Contents/Helpers/standin`, and you can link it into your `PATH`.

## Security model

Everything standin reads from Slack and GitLab was written by other people, and some of it will try to steer an AI.
The design assumes that.

- The only instruction source is your own DM with the bot, verified by user ID, team ID and DM channel ID.
  Every other text is data, and forwarding a message never gives it your authority.
- No Claude run both reads other people's text and holds a tool that writes as you.
  Research lane runs load none of your Claude settings, and their only tools are read-only calls that the daemon serves and records.
- Owner lane runs use your Claude setup, but their shell runs in Claude Code's sandbox and can write only inside the run's own directory.
  Connector tools whose names do not read as reads, such as send, post, create or delete, are denied.
- Claude processes get a scrubbed environment without the Slack or GitLab tokens.
  Only the executor, which is plain code, holds the write credentials.
- Slack posts never unfurl links, GitLab quick actions such as `/merge` are neutralized, and every executed action is written to an append-only audit table.
- `pause` in the DM, `standin pause`, the menu's Pause item, or a `PAUSE` file in the state directory stops all new runs and actions at once.

## Limits

- macOS runs no code while the Mac sleeps.
  A locked screen is fine, and on power standin keeps the Mac from idling into sleep.
  Closing the lid still sleeps the Mac unless it is in clamshell mode with power and an external display.
  After a wake, the Slack sweep and the GitLab poll pick up what arrived during sleep.
- GitLab events arrive up to 10 minutes late, because GitLab is polled.
- Spend caps in standin cannot see your interactive Claude use.
  `standin doctor` reminds you to check whether extra usage is turned on for your Claude account.
- The DMG is built for the architecture of the Mac that built it, and it is not notarized.
- Claude Code is the only harness today.
  Model work goes through a `Harness` trait, so another agent CLI can be added later.
- Jira and Confluence are not sources yet.

## Roadmap

These steps move more of the factory's work inside the box.
Each one keeps the two rules from [the factory](#the-factory) section, and anything that acts without your tap does so only through a policy entry you turned on.

1. More inputs.
   Add a task queue such as Jira, production alerts, and bug reports as sources, through the same intake that Slack and GitLab use.
2. A loop until CI passes.
   Let an owner lane run keep working on its own `standin/*` branch until tests, lint and the pipeline pass, and then ask once with the finished change.
3. Your voice.
   Today standin drafts replies to other people in plain, complete sentences.
   A voice file that you write, describing how you talk to your team, would let those drafts sound like you, so the edit before you approve gets shorter.
   The file would stay on your machine and be named in config.
4. Policy for low-risk changes.
   Let named kinds of change, in named projects, merge once CI is green, as an opt-in policy entry for each kind.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
swift test --package-path macos/Standin
```

Set `STANDIN_HOME` to a folder of your own, such as the checkout, so a development daemon never touches your real config and state.
git ignores `config.toml`, `.env` and `state/` in the checkout.

The repository layout:

```
crates/standin/        Rust daemon, CLI, and the mcp-read bridge
macos/Standin/         Swift menu bar app
scripts/make-dmg.sh    release build of the app and the DMG
docs/design.md         the design
src/, test/            v1 TypeScript daemon, removed once v2 reaches parity
```

## v1 (TypeScript)

v1 is the Node daemon in `src/`, configured with `config.json` and started with `./bin/standin run`.
It polls Slack and GitLab, and it keeps running until v2 reaches parity.
Its sources are the reference for v2's behavior, and they will be removed once v2 replaces them.

## License

Apache-2.0. See [LICENSE](LICENSE).
