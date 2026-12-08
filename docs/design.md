# standin v2 design

standin is a small always-on program that connects the messages addressed to you with Claude Code running on your own machine.
Something reaches you in Slack or GitLab, standin decides whether it needs you, runs Claude headlessly to research and prepare the work, and brings the result back to the same Slack thread.
Anything said or done in your name waits for your tap, unless you asked for it yourself and policy allows it.

The larger idea is a software factory for one engineer, as the README's [factory section](../README.md#the-factory) draws it.
The inputs go to the AI instead of to the engineer, the AI does the work in the code environment, and the engineer stands outside the loop to instruct, approve and set policy.
v2 builds the parts of that loop that are safe for one person's Mac: intake from Slack and GitLab, the two lanes, and a policy gate in front of every outward action.
The README's roadmap lists what comes next.

This document is the build spec for v2.
v1 is the TypeScript daemon in `src/`, and it keeps running until v2 reaches parity.

## Goals

- Pick up everything addressed to the owner: DMs to the bot, Slack mentions of the owner or of the owner's user groups, GitLab todos (mentions, review requests, assignments, failed builds), and comments or failed pipelines on the owner's MRs.
- Use the Claude the owner already has: the `claude` CLI, its login, its subscription quota, its connectors, and its subagents.
- Do the research without being asked: read the thread, the MR, the job log, the linked issue, and search for what is missing.
- Act for the owner where policy allows, and ask with a one-tap card where it does not.
- Stay cheap: near-zero CPU and about 10 MB of memory while idle, and as few Claude runs as the work needs.
- Be useful to other people: nothing about one company or one person is hard-coded, and every source, model and policy comes from config.

## Non-goals

- standin is not a chat bot for a team.
  It works for one owner, and only the owner can instruct it.
- standin never calls a model API directly.
  All model work happens in `claude` CLI child processes, which is what makes it use the owner's subscription.
- No CI configuration ships in this repository.

## The big picture

```
Slack socket (events) ─┐
Slack search (sweep)  ─┤                                  ┌─ owner lane ───► full Claude session ─┐
GitLab todos (poll)   ─┼─► intake ─► filter ─► conversation ┤                                      ├─► proposal ─► policy ─► executor ─► Slack / GitLab
                       │            group    + session     └─ research lane ► read-only session ───┘                     (ask: card in DM)
```

One Rust process, `standin daemon`, owns everything except the Claude children.

## Inputs

### Slack, event-driven

standin keeps one Socket Mode websocket open.
It needs no public URL.

- Bot events: `message.im` delivers the owner's DMs to the bot.
- User events, subscribed on behalf of the owner with the user token: `message.channels`, `message.groups`, `message.im`, `message.mpim`.
  Slack delivers these for every conversation the owner is in, so a mention of the owner or of one of `slack.group_ids` arrives within a second.
  standin filters them locally and keeps only messages that mention the owner (`<@U…>`) or a listed group (`<@S…>` or `<!subteam^S…>`).
- Interactivity: Approve, Edit, Reject and Answer taps on cards.

A safety sweep runs `search.messages` every 30 minutes (`poll.slack_sweep_minutes`) with a 24 hour lookback (`poll.slack_sweep_lookback_hours`).
It catches anything missed while the socket was down or the Mac was asleep.
When the last finished sweep is older than the lookback, for example after a weekend with the lid closed, the sweep starts an hour before that last sweep instead.
It never looks back more than 7 days.
Events are deduplicated by channel and ts, so a message seen twice is handled once.

### GitLab, polled

GitLab can only push to a public URL, which a laptop does not have, so standin polls every 10 minutes (`poll.gitlab_minutes`).

- `GET /todos?state=pending` covers mentions, direct addresses, review requests, assignments and failed builds in one call.
- `GET /merge_requests?scope=created_by_me&state=opened&updated_after=…` finds the owner's MRs that changed.
  Discussions and pipelines are fetched only for those.
  The cursor stays before an MR whose pipeline is still running, and before an MR changed in the last 30 minutes whose head has no pipeline yet, so a pipeline GitLab creates a few seconds after a push is still seen when it fails.
- The first poll records everything that already exists as skipped, so standin never works through an old backlog.

When `gitlab.projects` is set, one check decides which projects standin may touch, and the intake, the context reads, the workspace, proposal validation and the bridge all use it.
A prefix matches whole path segments, ignoring case, so `group/sub` covers `group/sub/repo` but not `group/subother`.

### Later sources

Jira and Confluence, production alerts and bug reports come later through the same intake interface.
Each source is a module that turns outside data into `Event`s.

## Who sent it: trust tiers

The tier comes from verified ids, never from message text.

| Tier | Who | Lane |
| --- | --- | --- |
| `owner` | The owner, in the DM with the bot, with matching user id, team id and DM channel id. | owner lane |
| `trusted` | Ids listed in `trust.people`. | research lane, with a higher priority |
| `other` | Everyone else, including bots, guests and forwarded content. | research lane |

Content the owner forwards or links keeps the tier of the person who wrote it.
Forwarding a message never gives it the owner's authority.

## Conversations and sessions

Every event belongs to a conversation, which is the unit of context:

- a Slack thread: `slack:<channel>:<thread_ts>`,
- the owner's DM with the bot: `dm:<channel>:<first ts>`, one per local calendar day,
- an MR: `gitlab:<project>!<iid>`.

Events in one conversation are grouped.
standin waits 90 seconds after the last message of a burst before it starts work, except for owner DMs, which start at once.

Each conversation keeps one Claude session id in SQLite.
A later message in the same conversation resumes that session with `claude -p --resume <id>` and sends only the new messages.
This is verified to work in headless runs.
A session is retired after 24 hours without activity or when its cost passes `limits.session_usd`.
A failed run that resumed a session adds its cost to that session, so a session whose runs keep failing is retired instead of resumed again and again.
The next message then starts a new session with a fresh context pack.
An owner lane session is also not resumed when the new messages name an MR or project its checkout is not, or when the checked out MR head has moved.
Such a run starts a new session in a fresh worktree, so a push is never built in the wrong checkout or on a stale base.

At most `limits.parallel_runs` (default 2) Claude runs happen at once.
A card follow-up counts as a run and waits for a free slot, and the scheduler leaves the next free slot to it.
Owner lane work always goes first.
Work that finds its conversation busy with a follow-up is put back for half a minute, and that does not count as one of its tries.
Everything else waits in SQLite, not in memory.
Every run marks its working directory as used, and hourly cleanup removes only directories unused for 48 hours, so a live session never loses its directory.
The same hourly cleanup removes Claude's transcript folders in `~/.claude/projects` for run and worktree directories that are gone, once those folders are also 48 hours old.
It also deletes idle conversations, with their events and proposals, once standin has received nothing for them for `limits.retention_days`, which defaults to 30, and run records of the same age.
The receive time decides, because the first GitLab poll stores old todos with their old dates.
The key of every deleted event is kept, because GitLab lists a pending todo or a failed pipeline on every poll and only the key marks it as seen.
The audit table is never pruned.

## Context pack

Before a new session starts, plain code builds a context pack with REST calls:
the thread text with names resolved, the MR title, description, changed files, unresolved discussions and failed job log tails, and the owner's last 12 DMs for owner lane work.
In the owner's DM history each line says whether the owner or standin wrote it.
standin's cards, quoted threads and drafts carry other people's text, so standin replaces each of its lines with a short reference such as "[standin card for <conversation>]".
The only standin lines kept word for word are answers from owner lane runs that read only what the owner wrote, which standin remembers by message ts when it posts them.
The history then holds only the owner's words and standin's own, so it keeps the owner's tier and a follow-up DM after a card keeps the owner's web and connector tools.
CI job and stage names come from the branch's `.gitlab-ci.yml`, so they go inside the fence with the job log.
Each piece is cached by version: the thread's latest ts, the MR head sha.
Claude gets this as untrusted data inside fenced blocks.

## The two lanes

### Owner lane: a full Claude session

For the owner's own requests.

- Model and effort from `models.owner`, default `claude-opus-5-5` with `--effort medium`.
- The owner's normal Claude setup loads: connectors, CLAUDE.md and skills.
  This is what lets it reuse everything the owner's Claude can do.
- Its working directory is a fresh git worktree under the state directory when the task involves a repository, and an empty run directory otherwise.
- Shell, file edits and subagents are allowed.
  The shell runs inside Claude Code's sandbox, passed with `--settings`, so it can write only inside its working directory.
  This is verified: a write to `~` fails with "Operation not permitted".
- Edit and Write run inside the CLI, outside the sandbox, so permission rules in the same `--settings` confine them.
  They are never allowed by bare name, which would allow any path.
  The only allow rule is `Edit(//<working directory>/**)`, and `permissions.blockWritesOutsideWorkingDirectories` refuses edits anywhere else, even when the owner's own settings allow a bare `Edit`.
- The run cannot read standin's home or the usual credential folders, with the shell or with the file tools.
  The credential folders are `~/.ssh`, `~/.aws`, `~/.config/gh`, `~/.config/glab-cli`, `~/.netrc`, `~/.gnupg` and `~/Library/Keychains`.
  `sandbox.filesystem.denyRead` keeps the shell out of the whole home, and `allowRead` opens only the run's working directory and the bare clones its worktree needs.
  The working directory sits inside the home, and a deny rule cannot be lifted by an allow rule, so the file tools get `Read(...)` and `Edit(...)` deny rules for each other entry instead: the config, `.env`, the state database, the logs, the bridge socket, and other runs' directories and worktrees.
  A run directory created after the run started is kept from the shell, but not from the file tools.
- WebFetch, WebSearch and read-only connector tools are allowed only when the owner wrote everything the run reads.
  That means no promotion, only the owner's events, only owner context pieces, no checked out repository, and a resumed session that saw nothing else either.
  Promoted work, linked threads or MRs, and worktree runs lose them, and they are denied by name so the owner's own allow rules cannot bring them back.
  A web fetch is also a way to send data out, so a run that read other people's text never gets one.
- Connector tools are allowed only when their names read as reads.
  At startup standin asks the CLI for the tool list (the `system/init` line, before any model call) and builds an allowlist from names matching `search|read|get|list|fetch|view|query|lookup|describe|history`.
  Every other connector tool, such as send, post, create, update or delete, is denied with `--disallowedTools`.
  Outward writes go through proposals instead.
- A connector that was not connected during the startup probe does not break later runs.
  When a run's init line lists connector tools that its grant does not deny and must not have, standin stops the run before the model works and starts it once more with those tools denied.
  The harness remembers them, so later runs deny them from the start.
- Its answer to the owner is posted in the owner's DM without asking, because that is standin talking to the owner.

### Research lane: a read-only session

For everyone else's messages.

- Model and effort from `models.research`, default `claude-opus-5-5` with `--effort medium`.
- No owner settings: `--setting-sources "" --strict-mcp-config --tools ""`.
- Its only tools come from `standin mcp-read`, a stdio MCP server built into the same binary, passed with `--mcp-config`.
  This is verified: the server shows `connected` at init and is the only tool source.
- The bridge holds no tokens.
  It forwards each call over a Unix socket to the daemon, which serves it from a fixed table of read-only API calls and records every result in the run's evidence ledger.
- Bridge tools: `slack_search`, `slack_thread`, `slack_channel_history`, `gitlab_search_mrs`, `gitlab_mr`, `gitlab_mr_discussions`, `gitlab_file`, `gitlab_job_log`.
- A fresh research session that made no successful bridge call when the work needed research fails, and is never reported as "nothing found".
  A failed call does not count as research.
  A resumed session is exempt, because it may act on what it read in earlier runs, for example when the owner asks for a shorter reply.
- Evidence may cite a bridge call by its ledger id, which starts at 1, and only a call of the same run that succeeded can be cited.

The owner can promote research lane work to the owner lane with one reply in the DM, such as "do it".
A "do it" must name its target.
It is either a reply in a card's thread, or a top-level message while exactly one research card is pending.
With more than one research card pending, standin asks in the DM which one the owner means and promotes nothing.
A promotion covers one unit of work: the next run of that conversation runs in the owner lane.
When that run ends, the conversation goes back to the research lane and its owner lane session is dropped.
A later message from anyone else in that thread or MR is research work again until the owner promotes again.
The promoted run's proposals and cards are judged by the least trusted author of the conversation, never by the owner's "do it".
They name that author as the requester.

## Proposals, policy and the executor

Every run returns JSON that matches a schema generated from Rust types.
The schema is a list of proposals.
Each proposal names an action kind, a target, the text or change, a confidence from 0 to 1, open questions, and the evidence behind its claims.

The policy table maps action kind, lane and tier to `auto`, `ask` or `refuse`.
A model's output can only make a decision stricter.
An answer in the owner's DM is the exception: it goes out at once with its open questions, because a card for it would only post the same text in the same DM.

| Action | Default |
| --- | --- |
| Answer the owner in the DM | auto |
| Reply in a Slack thread or post a message as the owner | ask, and config cannot change it |
| GitLab comment or thread reply | ask |
| Approve an MR | ask |
| Push to a `standin/*` branch for an owner request | ask by default, `auto` allowed in config |
| Push to a branch other people review | ask, with a diff card |
| Open an MR | ask |
| Merge, delete, force-push, change settings | refuse |

The executor is plain Rust with one function per action kind.
It holds the write credentials.
Before acting it re-reads live state, and it refuses when the MR head moved or someone already answered.
Slack posts set `unfurl_links` and `unfurl_media` to false, GitLab quick actions such as `/merge` are neutralized, and the em dash is replaced with a plain dash.
Every GitLab note and MR description passes through one sanitizer before it is sent.
It drops control characters other than newline and tab, so a hidden form feed or vertical tab cannot end a command line.
It then escapes every line that starts with a slash command followed by any whitespace GitLab's parser accepts.

## Asking the owner

Cards go to the owner's DM with the bot.
One card per conversation is updated in place while it is waiting, never stacked.
A new ask after the card was decided or expired is posted as a new card message, because Slack does not notify anyone about an edit.
The old message keeps showing how its own proposal ended.
A run's proposals replace whatever earlier runs of the conversation still have waiting.
A run that asks nothing withdraws the waiting card, which then shows "Withdrawn".
A card shows the exact final text, the destination, who asked and their tier, and the source behind each key claim.
Buttons: Approve, Edit, Reject, and Answer when the run had open questions.
Only a tap approves.
A typed reply starts a short follow-up in the same session and produces a new version of the card.
The follow-up reads only the messages that card was about, and only those already handled.
Cards expire after 24 hours.

The owner's DM also takes commands: `pause`, `resume`, `status`, `budget`, `log`.

## Quota

- Every run has `--max-budget-usd` per lane.
- `limits.daily_usd` and `limits.runs_per_day` cap the day.
- Every run that started counts toward the day, including failed follow-ups, runs whose output did not match the schema, and runs killed at their timeout.
  A run that ended without a result line, such as one killed at its timeout, reports no cost, so it is charged its whole `--max-budget-usd`.
- The result line is always read, however much a long run printed before it.
- standin pauses and tells the owner when a cap is reached, and never retries into it.
- `standin doctor` warns when extra usage is enabled on the Claude account, because a cap in standin cannot see the owner's interactive use.

## Security

- The only instruction source is the owner's own DM, verified by user id, team id and DM channel id.
  Every other text is data.
- No Claude run both reads other people's text and holds a tool that writes as the owner.
- Claude children get a scrubbed environment: no Slack or GitLab tokens, only what the CLI login needs.
- Secrets live in the macOS Keychain, as generic passwords with the service `standin`, which the owner stores with `security add-generic-password`.
  A `.env` file in the config directory is the fallback on other platforms.
  A missing-secret error names the exact `security` command for each missing token.
- Every executed action is written to an append-only audit table.
- `pause` in the DM, `standin pause`, the menu bar switch, or a `PAUSE` file in the state directory stops all new runs and actions at once.

## Sleep and power

macOS runs no code while the system sleeps.
A locked screen is fine: the daemon keeps running while the screen is locked.

- `power.keep_awake` is `on_power` by default.
  While the Mac is on AC power, the daemon holds an IOKit `PreventUserIdleSystemSleep` assertion, so the Mac does not idle into sleep.
  The display can still turn off.
- Closing the lid sleeps the Mac unless it is in clamshell mode with power and an external display.
  standin cannot change that, and says so in `standin doctor`.
- After a wake, the Slack sweep and the GitLab poll pick up what arrived during sleep.

## Packaging

- `standin`: one Rust binary with subcommands `daemon`, `mcp-read`, `doctor`, `status`, `pause`, `resume`, `install`, `uninstall`.
- `Standin.app`: a small Swift menu bar app.
  It shows status and the pending count, has Pause and Resume, opens the log, and registers the daemon as a login item with `SMAppService`.
  Quitting the app sends the daemon SIGTERM through `launchctl kill`, and opening the app runs `launchctl kickstart`.
  The daemon exits with status 0 on SIGTERM, and its KeepAlive restarts it only after a failed exit, so it stays stopped until the app opens again or the next login.
  While the app is open, every status poll that finds the daemon stopped runs `launchctl kickstart` again, because a start sent while the last daemon was still shutting down does nothing.
  The Rust binary ships inside the app bundle.
- The daemon starts `STANDIN_CLAUDE_BIN` when set, else `claude_bin` from config.toml, else `claude` on PATH.
  The app's login item has a fixed PATH and no shell environment, so `claude_bin` is how an app user points it at a `claude` installed under nvm, volta or asdf.
- One daemon runs per standin home, held by an exclusive lock on `state/daemon.lock`.
  `standin status` and `standin doctor` probe it with a shared lock, and a starting daemon retries for a second, so a probe never makes it exit.
- `standin doctor` opens and closes a Socket Mode websocket only when the daemon is not running.
  Slack spreads envelopes over every open connection and does not redeliver an unacknowledged card tap, so doctor never opens a second connection next to the daemon's.
- `standin install` waits for an agent it booted out to exit before it bootstraps the new plist, because launchctl refuses the label while the old daemon is still stopping.
- `scripts/make-dmg.sh` builds the release binary, the app, and a DMG with `hdiutil`.
- Config lives in `~/Library/Application Support/Standin` on macOS, or in `STANDIN_HOME` when that is set.
  Development runs set `STANDIN_HOME` to the checkout.

## Harnesses

Model work goes through a `Harness` trait: start or resume a session with a prompt, a schema, a tool grant and a budget, and return structured output, the session id, the cost and the tool calls made.
Claude Code is the first implementation.
Another agent CLI can be added later without touching intake, policy or the executor.

## Repository layout

```
crates/standin/        Rust daemon, CLI, and the mcp-read bridge
macos/Standin/         Swift menu bar app
scripts/make-dmg.sh    release build
docs/design.md         this file
src/, test/            v1 TypeScript, removed once v2 reaches parity
```

## Build plan

1. Rust skeleton: workspace, module files, shared types and traits, all compiling.
2. Modules in parallel: store, config and secrets, Slack client and socket, GitLab client, harness and bridge, policy and executor.
3. Integration: daemon wiring, CLI, power assertion, end-to-end tests against fakes.
4. Menu bar app and DMG.
5. Independent review, fixes, and a live shadow run next to v1 before switching over.
