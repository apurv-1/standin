# standin

An always-on agent that works your GitLab and Slack queue while you do something else.
It runs on your machine, uses your existing Claude Code login, and asks you in a Slack DM before it says anything in your name.

## What it does

| When this happens | standin prepares | Default |
| --- | --- | --- |
| You are added as a reviewer on an MR, or the MR gets new commits | An independent code review at that exact commit. MRs from forks are reviewed too. | Approves on its own when two separate review passes both find nothing. Otherwise it drafts the review comments and asks you. |
| Someone leaves unresolved comments on your MR | A fix commit, plus a reply for each thread | Pushes the fix on its own. Asks before posting the replies. A fix that touches CI configuration or a lockfile waits for you. |
| The pipeline fails on your MR | A fix commit based on the failed job logs | Pushes the fix on its own. |
| You are mentioned on a GitLab MR or issue | A reply draft. When no reply is needed, the todo is marked done. | Asks you. |
| You, or a Slack user group you list, are mentioned in Slack | A reply draft, written after reading the thread. A group mention that needs no answer from you gets no draft. | Asks you. |
| You DM the standin bot an instruction | A Slack message to a channel or a person, or a new merge request in one of your repositories | Always asks you. See [Instructions by DM](#instructions-by-dm). |

"Asks you" means a Slack DM from the standin bot with **Approve**, **Reject**, and **Edit** buttons.
That DM is the remote control.
After you tap Approve, the DM changes to "Working on it" right away, and then to the result.
It works from your phone with normal Slack push notifications.

The rule behind the defaults is simple.
Code actions run on their own, because CI, reviewers, and git history can catch and undo them.
Words wait for you, because a message sent as you cannot be unsent.

## How it works

```
GitLab poll (REST) ─┐
                    ├─> events ─> handler ─> proposal ─> policy ─┬─ auto ─> execute ─> DM "done"
Slack poll (REST)  ─┘   (SQLite)  (headless Claude Code)        └─ ask ──> DM with buttons ─> execute
```

1. Two pollers turn things that need you into events.
   Each event has a unique key, so polling twice never does the work twice.
2. A handler runs a headless Claude Code session (`claude -p`) for the event.
   A handler that fails is tried once more before the event is reported to you as failed.
   Reviews get read-only file access to a fresh worktree of the MR.
   Fixes get edit access to a fresh worktree and nothing else: no shell, no network, no connectors.
3. The handler returns a proposal: a prepared commit, a review, a reply draft, a new Slack message, or a new merge request.
4. Policy decides whether the proposal runs now or waits for your tap.
5. The executor re-reads GitLab right before acting.
   It refuses to push if the branch moved, and refuses to approve if new commits landed after the review.

standin keeps its own clones and worktrees under its state directory.
It never touches your working copies.
For an instruction about a repository, it reads only the folder names under `workDir` and the `origin` URL of the one you named.

## Setup

You need Node 24 or newer, the `claude` CLI logged in, `git` with SSH access to GitLab, and `glab` logged in (or a GitLab token).
standin reads Slack itself, with your user token, so it needs no Slack connector or plugin in Claude.

### 1. Create the Slack app

1. Open https://api.slack.com/apps, choose **Create New App**, then **From a manifest**.
2. Pick your workspace and paste the contents of [slack-app-manifest.yaml](slack-app-manifest.yaml).
3. Install the app to the workspace.
   Your workspace may require admin approval for this step.
4. Collect three tokens:
   - **Bot token** (`xoxb-`): OAuth & Permissions page.
   - **User token** (`xoxp-`): the same page.
     standin posts replies you approved with it, as you.
     It also reads Slack with it: it searches for your mentions, reads the thread around one, and looks up the channel or person a DM instruction names.
     If you change the scopes in the manifest later, reinstall the app and copy the new user token, because Slack issues a new one.
   - **App token** (`xapp-`): Basic Information page, App-Level Tokens, with the `connections:write` scope.

### 2. Configure

Both config files live in the standin checkout, next to the code.
git ignores them, so your member ID and tokens never get committed.
To keep them somewhere else, set `STANDIN_CONFIG_DIR` to that folder.

```bash
cp config.example.json config.json
```

Edit `config.json` and set `slack.ownerUserId` to your Slack member ID.
You find it in Slack under your profile, in the three-dot menu, as **Copy member ID**.

The example sets `workDir` to `~/code`.
Point it at the folder that holds your repositories, or set it to `null` if you do not want instructions about repositories.

The example sets `git.signingKey` to `~/.ssh/id_ed25519.pub`, so commits are signed with that key.
Point it at your own SSH public key, or set it to `null` for unsigned commits.

Put the secrets in `.env` in the same folder and make the file private:

```
SLACK_BOT_TOKEN=xoxb-...
SLACK_APP_TOKEN=xapp-...
SLACK_USER_TOKEN=xoxp-...
```

```bash
chmod 600 .env
```

`GITLAB_TOKEN` is optional.
Without it, standin uses the token that `glab` already holds.

### 3. Check and run

```bash
npm install
```

```bash
./bin/standin doctor
```

```bash
./bin/standin run
```

To keep it running after reboots, install the LaunchAgent.
The command writes the plist and prints the one `launchctl` line for you to run.
When launchd stops the daemon, standin kills the Claude run in progress and picks the event up again on the next start.
Only one daemon can run per `stateDir`, so `standin run` exits with an error while the LaunchAgent is loaded.

```bash
./bin/standin install
```

`./bin/standin uninstall` removes the plist and prints the `launchctl` line that stops the daemon.

## Remote control

DM the standin bot in Slack:

- `pause` stops polling and stops starting new work.
- `resume` continues.
- `status` shows whether standin is paused, pending approvals, queued events, and agent runs in the last 24 hours.
- Any other text is an instruction, described in the next section.

The three commands also exist on the command line: `standin pause`, `standin resume`, `standin status`.

## Instructions by DM

Send the standin bot a DM in plain words, and it prepares the action for you.
Three examples:

- `send a message to #backend saying the deploy is done`
- `tell Priya I will review her MR after lunch`
- `in the billing-api repo rename the env var FOO to BAR and open an MR`

standin answers "On it." and works on the instruction like on any other event.
The result is the same DM with **Approve**, **Reject**, and **Edit** buttons.
Nothing from an instruction is sent, pushed, or opened without your Approve tap.
That holds whatever the policy says, because a model picked the channel, the person, or the code change.

Two kinds of action are supported.

- **A Slack message.**
  standin looks up the channel or the person, and shows you the destination and the exact text.
  If it finds no match, or more than one, it tells you and drafts nothing.
  When you give exact wording, that wording is used.
  Approving posts a new message as you, in the channel or as a direct message.
- **A merge request.**
  `workDir` is the folder that holds your repositories, for example `~/code`.
  You name a repository by its folder name there.
  standin reads the `origin` URL of that folder to find the GitLab project, and refuses a project on another host or outside `projects`.
  For a code change, it edits a fresh checkout of the default branch in its own state directory, commits, and shows you the title, the description, and the changed files.
  Approving pushes a new branch named `standin/<slug>-<commit>` and opens the merge request.
  The push can only create that branch: it fails if the branch already exists, and it never goes to the default branch.
  You can also ask for a merge request for a branch that is already on GitLab, for example `open an MR for branch feature/x in billing-api`.
  Then nothing is pushed.

Anything else gets a short answer instead of a proposal: a question, an unclear instruction, a repository that is not under `workDir`, or more than one action in one message.
An instruction can be up to 4000 characters long.
While standin is paused, an instruction is queued and starts after `resume`.

## Config

| Key | Default | Meaning |
| --- | --- | --- |
| `gitlab.host` | `gitlab.com` | GitLab host name, without scheme or path. |
| `slack.ownerUserId` | required | Your Slack member ID. Only this user can approve. |
| `slack.groupIds` | `[]` | Slack user group IDs, for example `["S012ABC"]`, whose mentions also count as mentions of you. Search Slack for a message that mentions the group: it shows the group as `<@S...>`. |
| `policy.mr_push_fix` | `auto` | Push fix commits to your own MR branches. |
| `policy.mr_approve` | `auto` | Approve MRs that passed both review passes clean. |
| `policy.mr_review_comments` | `ask` | Post review findings. |
| `policy.gitlab_note` | `ask` | Post GitLab comments and thread replies. |
| `policy.slack_reply` | `ask` | Post Slack replies as you. A message from a DM instruction always asks. |
| `policy.mr_open` | `ask` | Open a merge request. Only DM instructions produce one, and those always ask. |
| `poll.gitlabSeconds` | `60` | GitLab poll interval. This poll costs no Claude usage. |
| `poll.slackSeconds` | `60` | Slack poll interval, at least 10. Each poll is one Slack search per ID: you and each group in `slack.groupIds`. It uses no Claude usage. |
| `limits.agentRunsPerDay` | `500` | Hard cap on Claude runs per 24 hours. standin pauses itself and tells you when it is reached. |
| `limits.fixAttemptsPerMr` | `3` | Fix pushes per MR before standin stops trying. |
| `limits.runBudgetUsd` | `5` | Spend cap for a single run. |
| `models.work` | `opus` | Model for reviews, fixes, and drafts. |
| `git.signingKey` | `null` | Path to an SSH public key. When set, commits are signed with it. |
| `projects` | `[]` | Project path prefixes standin may act on. Empty means all. |
| `stateDir` | `.state` in the standin checkout | Directory for the database, managed clones, worktrees, and the log. git ignores it. Absolute, or starting with `~/`. |
| `workDir` | `null` | Folder that holds your repositories, for example `~/code`. A DM instruction names a repository by its folder name there. Absolute, or starting with `~/`. `null` turns repository instructions off. |

Set any policy to `ask` to get a button for it, or to `auto` to let it run.
Proposals that come from a DM instruction wait for your tap under either setting.

## Safety model

Everything standin reads from GitLab and Slack was written by other people, and some of it will try to steer an AI.
The design assumes that.
The one exception is a DM that you send to the standin bot: that text is your instruction.
Everything a run reads while carrying it out, in Slack or in a repository, is still treated as data.

- **The model never holds credentials for actions.**
  Claude runs prepare proposals.
  Plain code pushes, approves, and posts, after policy and after re-checking state.
- **Runs are boxed in.**
  Review runs can only read files in the MR worktree.
  Fix runs can only read and edit files there.
  A run that makes the code change for a DM instruction has the same limits, in a fresh checkout of the default branch.
  None of them has a shell, network access, or connectors.
  Runs that draft a GitLab reply, sort a DM instruction, or write a merge request text have no tools at all.
  No run reads Slack.
  standin reads the thread itself and hands it to the run as untrusted text.
  No run loads your user, project, or local Claude Code settings, so the plugins and hooks you configured there stay out.
- **Automatic approval needs two independent passes.**
  The second pass is told to find a reason not to approve.
  A truncated diff is never approved automatically.
- **Replies never get ahead of the fix they describe.**
  When a fix push fails, is rejected, or waits for you, the thread replies from the same event wait for you too, whatever the policy says.
- **GitLab comments say an AI drafted them.**
  Every comment standin posts on GitLab ends with the line `_[Drafted with AI assistant]_`.
  Slack replies do not get it.
- **Approval and push are pinned to a commit.**
  GitLab rejects the approval if the MR head changed.
  The push uses a lease on the commit the fix was built on.
  standin reviews MRs from forks, and never pushes to one.
- **Only you can approve, and only you can instruct.**
  Button clicks from any other Slack user are ignored.
  So is a DM from anyone else, and nothing written in a channel, a thread, or a repository counts as an instruction.
- **An instruction never acts on its own.**
  Every proposal from a DM instruction waits for your Approve tap, also under an `auto` policy.
  A new branch is pushed in a way that can only create it, never overwrite one.
- **A crash never repeats an action.**
  A proposal that was mid-execution at a crash is marked failed and reported, not retried.
  An event that had already started submitting its drafts is marked failed and reported too, not handled again.

## Known limits

- Fix runs cannot run your test suite, because they have no shell.
  CI is the test run.
  If the pipeline fails, that failure becomes the next event, up to `limits.fixAttemptsPerMr`.
  The same goes for a code change from a DM instruction, so read the diff of the merge request it opens.
- A DM instruction covers one action: one Slack message, or one merge request.
  The approval DM for a new merge request shows the changed files and line counts, not the full diff.
- If your commit signing key is a hardware key that needs a touch, unattended signed commits cannot work.
  Use a signing key that does not need presence for `git.signingKey`.
- Commits use the git identity that applies to the state directory, and `standin doctor` prints it.
  If you set your identity with `includeIf "gitdir:..."`, add a matching block for the state directory.
- Slack mentions arrive after up to `poll.slackSeconds`, plus the few seconds Slack takes to index a message for search.
- Mentions from before standin first polled are never answered.
- Review findings are posted as one summary note, not as inline diff comments.

## Development

```bash
npm run typecheck
```

```bash
npm test
```

Source runs directly on Node with type stripping.
There is no build step.
[src/types.ts](src/types.ts) holds every shared contract and is the place to start reading.
