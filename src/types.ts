// Shared contracts for standin.
// Every module codes against these types. Change them here first, never locally.
//
// Flow: source -> Event -> handler -> ProposalDraft -> policy -> (auto: execute) | (ask: Slack DM -> execute).
// Node runs these files directly with type stripping, so use erasable syntax only:
// no enums, no parameter properties, no namespaces, and import with the ".ts" extension.

// ---------- Config ----------

/** What the agent can do on the owner's behalf. Each kind has exactly one executor. */
export type ActionKind =
  | 'mr_push_fix' // push a prepared commit to the source branch of the owner's own MR
  | 'mr_approve' // approve an MR the owner was asked to review
  | 'mr_review_comments' // post review findings as one note on an MR
  | 'gitlab_note' // post a comment or thread reply on an MR or issue
  | 'slack_reply' // post a Slack message as the owner
  | 'mr_open'; // open a merge request, pushing a prepared branch first when there is one

/** "auto" executes without asking. "ask" waits for the owner to tap Approve in Slack. */
export type Policy = 'auto' | 'ask';

export interface Config {
  gitlab: {
    /** Host only, for example "gitlab.com". */
    host: string;
    token: string;
  };
  slack: {
    /** xoxb- token of the standin app. Used for the approval DM. */
    botToken: string;
    /** xapp- token. Used for Socket Mode. */
    appToken: string;
    /** xoxp- token of the owner. Used only to post approved replies as the owner. */
    userToken: string;
    /** Slack user id of the owner, for example "U012ABC". Only this user can approve. */
    ownerUserId: string;
    /** Slack user group ids, for example "S012ABC", whose mentions also count as mentions of the owner. */
    groupIds: string[];
  };
  policy: Record<ActionKind, Policy>;
  poll: { gitlabSeconds: number; slackSeconds: number };
  limits: {
    /** Hard cap on headless Claude runs per rolling 24 hours. The daemon pauses itself when reached. */
    agentRunsPerDay: number;
    /** Maximum automatic fix pushes per MR. Stops fix loops. */
    fixAttemptsPerMr: number;
    /** Passed to `claude --max-budget-usd` for each run. */
    runBudgetUsd: number;
  };
  models: {
    /** Model for reviews, fixes, and reply drafts. */
    work: string;
  };
  git: {
    /** Path to an SSH public key. When set, commits are made with `-S` using this key. */
    signingKey: string | null;
  };
  /** Project path prefixes the agent may act on, for example ["mygroup/"]. Empty means every project. */
  projects: string[];
  /** Directory for the database, managed clones, worktrees, and logs. */
  stateDir: string;
  /**
   * Folder that holds the owner's repositories, for example "~/code". Null turns repository instructions off.
   * standin only reads the repository names and their origin URLs there. It never edits these checkouts.
   */
  workDir: string | null;
}

// ---------- GitLab domain ----------

/**
 * A merge request, always addressed through its TARGET project: `projectId`, `projectPath`, and
 * `sshUrl` belong to the project the MR was opened against, also when the source branch lives in a fork.
 */
export interface MrRef {
  /** Id of the target project. */
  projectId: number;
  /** Path of the target project, for example "group/sub/repo". */
  projectPath: string;
  iid: number;
  title: string;
  webUrl: string;
  sourceBranch: string;
  targetBranch: string;
  /** Head commit of the source branch when the MR was read. */
  headSha: string;
  /** GitLab username of the author. */
  author: string;
  /**
   * SSH clone URL of the target project. It serves the MR head as "refs/merge-requests/<iid>/head",
   * so fork MRs can be fetched from it too.
   */
  sshUrl: string;
  /** True when the source branch lives in a fork, which standin never pushes to. */
  fromFork: boolean;
  /** False once the MR is merged or closed. standin never pushes to or approves such an MR. */
  open: boolean;
}

export interface ThreadNote {
  id: number;
  author: string;
  body: string;
  /** New-side file path and line for diff notes, otherwise null. */
  file: string | null;
  line: number | null;
}

/** An unresolved discussion on an MR. */
export interface FeedbackThread {
  discussionId: string;
  notes: ThreadNote[];
}

export interface FailedJob {
  id: number;
  name: string;
  stage: string;
  webUrl: string;
  /** Last lines of the job log, already truncated by the client. */
  logTail: string;
}

export interface GitlabTodo {
  id: number;
  /** GitLab action name: "mentioned" or "directly_addressed". */
  action: string;
  targetType: 'MergeRequest' | 'Issue';
  projectId: number;
  projectPath: string;
  iid: number;
  targetTitle: string;
  targetUrl: string;
  author: string;
  body: string;
}

/** Where a GitLab comment goes. */
export interface NoteTarget {
  projectId: number;
  kind: 'merge_requests' | 'issues';
  iid: number;
}

/** Thin, typed wrapper over the GitLab REST API. Throws on any non-2xx response. */
export interface Gitlab {
  /** Username of the token owner. Cached after the first call. */
  me(): Promise<string>;
  /** Open, non-draft MRs where the owner is a reviewer and has not approved yet. */
  listReviewMrs(): Promise<MrRef[]>;
  /** Open MRs authored by the owner. */
  listMyMrs(): Promise<MrRef[]>;
  /** Fresh copy of one MR. Used to re-check headSha right before acting. */
  getMr(projectId: number, iid: number): Promise<MrRef>;
  /** Unresolved, resolvable discussions on the MR. */
  listUnresolvedThreads(mr: MrRef): Promise<FeedbackThread[]>;
  /** Failed pipeline for the MR's current head. Null when the head pipeline has not failed. One cheap call, no job logs. */
  failedPipeline(mr: MrRef): Promise<{ id: number; webUrl: string } | null>;
  /** Failed jobs of one pipeline with their log tails. Downloads job traces, so call it only for a new pipeline. */
  failedJobs(mr: MrRef, pipelineId: number): Promise<FailedJob[]>;
  /** Pending todos where the owner was mentioned or directly addressed. */
  listMentionTodos(): Promise<GitlabTodo[]>;
  markTodoDone(todoId: number): Promise<void>;
  /** Approve the MR, but only at exactly this sha. GitLab rejects the call when the head moved. */
  approve(mr: MrRef, sha: string): Promise<void>;
  /** Post a top-level comment. */
  createNote(target: NoteTarget, body: string): Promise<void>;
  /** Reply inside an existing discussion on an MR. */
  replyToThread(target: NoteTarget, discussionId: string, body: string): Promise<void>;
  /** One project by its full path, for example "group/sub/repo". */
  getProject(path: string): Promise<{ id: number; path: string; sshUrl: string; defaultBranch: string }>;
  /** True when the branch exists in the project. */
  branchExists(projectId: number, branch: string): Promise<boolean>;
  /** Opens a merge request that removes its source branch on merge. Returns the web URL of the new MR. */
  createMr(
    projectId: number,
    mr: { sourceBranch: string; targetBranch: string; title: string; description: string },
  ): Promise<string>;
}

// ---------- Events ----------

export type EventKind =
  | 'review_requested'
  | 'mr_feedback'
  | 'mr_pipeline_failed'
  | 'gitlab_mention'
  | 'slack_mention'
  | 'owner_instruction';

/** One message of a Slack thread, as the mention drafter reads it. */
export interface SlackThreadMessage {
  /** Display name of the sender. */
  user: string;
  ts: string;
  text: string;
}

/** Where an instruction's Slack message goes, or why no single place was found. */
export type SlackDestination =
  | { found: true; channelId: string; channelName: string }
  | { found: false; note: string };

/** Reads Slack with the owner's user token. Plain API calls, so no model can make up a result. */
export interface SlackReader {
  /** Messages after `afterTs` that mention any of `ids`, oldest first. The owner's own messages are left out. */
  searchMentions(ids: string[], afterTs: string): Promise<SlackMention[]>;
  /** The thread's messages, oldest first, at most the last 50. */
  readThread(channelId: string, threadTs: string): Promise<SlackThreadMessage[]>;
  /** Resolves a channel or person as the owner named it. Never guesses between several matches. */
  findDestination(target: string): Promise<SlackDestination>;
  /** The message a Slack permalink points to, with its thread. Null for a link that is not to a Slack message. */
  readLink(url: string): Promise<SlackLinkedThread | null>;
  /** The latest messages of a conversation before `beforeTs`, oldest first. */
  readRecent(channelId: string, beforeTs: string, limit: number): Promise<SlackThreadMessage[]>;
}

/** A Slack message the owner linked to, and the thread it belongs to. */
export interface SlackLinkedThread {
  url: string;
  channelId: string;
  /** Channel name with a leading "#", or empty for a direct message. */
  channelName: string;
  /** The linked message. */
  ts: string;
  /** The thread root. A reply in this thread goes here. */
  threadTs: string;
  thread: SlackThreadMessage[];
}

export interface SlackMention {
  channelId: string;
  channelName: string;
  /** Timestamp id of the message that mentions the owner. */
  ts: string;
  /** Thread root timestamp. Equal to `ts` when the message is not in a thread. */
  threadTs: string;
  /** Display name of the sender. */
  user: string;
  text: string;
  permalink: string;
}

export interface EventPayloads {
  review_requested: { mr: MrRef };
  mr_feedback: { mr: MrRef; threads: FeedbackThread[] };
  mr_pipeline_failed: { mr: MrRef; pipelineId: number; pipelineUrl: string; jobs: FailedJob[] };
  gitlab_mention: { todo: GitlabTodo };
  slack_mention: { mention: SlackMention };
  /** A DM the owner sent to the standin bot. `text` is a trusted instruction. `ts` is the timestamp id of the DM. */
  owner_instruction: { text: string; ts: string; channel?: string };
}

/** "skipped" marks something that already existed when standin first polled. It is remembered but never handled. */
export type EventStatus = 'new' | 'processing' | 'done' | 'failed' | 'skipped';

/**
 * A thing that happened and needs the agent.
 * `dedupeKey` is unique in the store, so re-polling never creates a second event. Formats:
 *   review_requested    "review:<projectPath>!<iid>@<headSha>"              (new commits trigger a new review)
 *   mr_feedback         "feedback:<projectPath>!<iid>:<highest note id>"    (new comments trigger a new fix)
 *   mr_pipeline_failed  "pipeline:<projectPath>!<iid>:<pipelineId>"
 *   gitlab_mention      "todo:<todoId>"
 *   slack_mention       "slack:<channelId>:<ts>"
 *   owner_instruction   "dm:<ts>"                                           (Slack delivers a DM again after a reconnect)
 */
export type StandinEvent = {
  [K in EventKind]: {
    id: number;
    dedupeKey: string;
    kind: K;
    payload: EventPayloads[K];
    status: EventStatus;
    /** How many times a handler failed on this event and the event was put back for another try. */
    attempts: number;
    error: string | null;
    createdAt: string;
  };
}[EventKind];

// ---------- Proposals ----------

export interface Finding {
  file: string | null;
  line: number | null;
  severity: 'blocker' | 'major' | 'minor';
  body: string;
}

export interface ActionPayloads {
  mr_push_fix: {
    mr: MrRef;
    /** Worktree that holds the prepared commit. Removed after execution or rejection. */
    worktree: string;
    /** The prepared commit. */
    commitSha: string;
    /** The remote head the commit was built on. The push is refused when the remote moved. */
    baseSha: string;
    commitMessage: string;
    /** Output of `git show --stat` for the commit, without the message. */
    diffStat: string;
  };
  mr_approve: {
    mr: MrRef;
    /** The sha that was reviewed. Approval is pinned to it. */
    sha: string;
  };
  mr_review_comments: {
    mr: MrRef;
    sha: string;
    findings: Finding[];
    /** Full Markdown note to post. Built from the findings. Editable by the owner. */
    body: string;
  };
  gitlab_note: {
    target: NoteTarget;
    /** Set to reply inside a thread. Null posts a top-level comment. */
    discussionId: string | null;
    /** Todo to mark done after posting, if the note answers a mention. */
    todoId: number | null;
    body: string;
  };
  slack_reply: {
    /** A channel id, or a user id for a direct message. */
    channelId: string;
    /** Channel or person name, for display only. Null when the handler did not look it up. */
    channelName: string | null;
    /** Thread root to reply in. Null posts a new top-level message. */
    threadTs: string | null;
    body: string;
  };
  mr_open: {
    projectId: number;
    projectPath: string;
    sshUrl: string;
    sourceBranch: string;
    targetBranch: string;
    title: string;
    description: string;
    /** Worktree that holds the prepared commit. Null when the branch already exists on GitLab and only the MR is created. */
    worktree: string | null;
    /** The prepared commit, pushed as `sourceBranch` before the MR is opened. Null together with `worktree`. */
    commitSha: string | null;
    /** Output of `git show --stat` for the commit, without the message. Null together with `worktree`. */
    diffStat: string | null;
  };
}

export type ProposalStatus =
  | 'pending' // waiting for the owner in Slack
  | 'approved' // owner approved, or policy is auto. Execution has not finished.
  | 'rejected'
  | 'executed'
  | 'failed';

/** What a handler returns. The daemon stores it, applies policy, and executes or asks. */
export type ProposalDraft = {
  [K in ActionKind]: {
    kind: K;
    /** Groups proposals about the same thing, for example "gitlab:group/repo!12" or "slack:C123:1700000000.000100". */
    subject: string;
    /** One line shown as the DM headline, for example "Fix for 2 review comments on !12". */
    title: string;
    /** Short Markdown explanation of what the agent did or wants to do, and why. */
    summary: string;
    /** Link the owner can open to see the context. */
    url: string;
    payload: ActionPayloads[K];
    /**
     * Set by a handler to force "ask" even when policy says "auto".
     * Handlers set this when the agent's own check found a reason for doubt.
     * The daemon also sets it on a thread reply whose fix push from the same event has not executed.
     */
    needsApproval?: boolean;
  };
}[ActionKind];

export type Proposal = ProposalDraft & {
  id: number;
  eventId: number;
  status: ProposalStatus;
  /** Policy that was applied when the proposal was created. */
  policy: Policy;
  /** Slack DM that carries this proposal, once posted. */
  slackChannel: string | null;
  slackTs: string | null;
  /** Result text on success, error text on failure. */
  result: string | null;
  createdAt: string;
};

// ---------- Store ----------

/** SQLite-backed state. All methods are synchronous (node:sqlite). */
export interface Store {
  /** Inserts an event, "new" unless told otherwise. Returns null when `dedupeKey` already exists. */
  insertEvent<K extends EventKind>(
    kind: K,
    dedupeKey: string,
    payload: EventPayloads[K],
    status?: 'new' | 'skipped',
  ): StandinEvent | null;
  /** True when an event with this `dedupeKey` exists, in any status. */
  hasEvent(dedupeKey: string): boolean;
  countEvents(status: EventStatus): number;
  /** Atomically takes the oldest "new" event and marks it "processing". */
  claimNextEvent(): StandinEvent | null;
  finishEvent(id: number, status: 'done' | 'failed', error?: string): void;
  /** Puts one "processing" event back to "new" after a failed try and adds one to its `attempts`. */
  retryEvent(id: number): void;
  /**
   * Finishes as "failed" every "processing" event that already has at least one proposal, and returns those events.
   * Such an event was past its handler, so its actions may have run. Called once at startup, before
   * requeueProcessingEvents.
   */
  failInterruptedEvents(error: string): StandinEvent[];
  /**
   * Puts "processing" events back to "new". At startup recover() calls it after failInterruptedEvents, so it
   * only requeues events whose handler never finished.
   */
  requeueProcessingEvents(): void;

  insertProposal(eventId: number, draft: ProposalDraft, policy: Policy, status: ProposalStatus): Proposal;
  getProposal(id: number): Proposal | null;
  /**
   * Moves a proposal from one status to another. Returns false and changes nothing when the
   * current status is not `from`. This is the guard against double execution on double taps.
   */
  transitionProposal(id: number, from: ProposalStatus, to: ProposalStatus, result?: string): boolean;
  /** Replaces the editable text (`payload.body`) of a pending proposal. */
  setProposalBody(id: number, body: string): void;
  setProposalSlackMessage(id: number, channel: string, ts: string): void;
  listProposals(status: ProposalStatus): Proposal[];
  /** Counts proposals of one kind for one subject, in any status except "rejected". */
  countProposals(kind: ActionKind, subject: string): number;

  recordAgentRun(label: string, costUsd: number): void;
  /** Number of agent runs in the last 24 hours. */
  agentRunsLastDay(): number;

  getCursor(key: string): string | null;
  setCursor(key: string, value: string): void;
  close(): void;
}

// ---------- Agent runner ----------

export interface AgentRequest {
  /** Short label for logs and the run counter, for example "review" or "slack-poll". */
  label: string;
  prompt: string;
  /** JSON Schema of the required structured output. */
  schema: object;
  /** Working directory for the run. */
  cwd: string;
  /** Model alias or id. */
  model: string;
  /**
   * Tool access for the run. Anything not granted here is denied.
   *   "none"        no tools at all
   *   "read"        Read, Grep, Glob inside cwd. No shell, no network, no MCP.
   *   "edit"        "read" plus Edit and Write inside cwd. No shell, no network, no MCP.
   * Slack is never read by a run. standin reads it itself and puts what is needed in the prompt.
   */
  access: 'none' | 'read' | 'edit';
  timeoutMs?: number;
}

/**
 * Runs one headless Claude Code session and returns its validated structured output.
 * Throws when the run fails, times out, or returns no structured output.
 * Throws `AgentBudgetError` without running when the daily run cap is reached.
 * Throws `AgentAbortedError` when the daemon is shutting down and killed the run.
 */
export type RunAgent = <T>(req: AgentRequest) => Promise<T>;

// ---------- Repos ----------

/** Managed clones and worktrees under `config.stateDir`. Never touches the owner's own checkouts. */
export interface Repos {
  /**
   * Fetches the MR from its target project and creates a fresh detached worktree at the MR's current head.
   * The head comes from "refs/merge-requests/<iid>/head", so this works for fork MRs too.
   * Returns the worktree directory and the sha that was checked out.
   */
  checkoutMr(mr: MrRef): Promise<{ dir: string; sha: string }>;
  /** `git diff <target>...HEAD` for the worktree. Cut at `maxBytes`, and `truncated` says whether it was. */
  diffAgainstTarget(dir: string, mr: MrRef, maxBytes: number): Promise<{ diff: string; truncated: boolean }>;
  /**
   * Stages every change in the worktree and commits it. Returns null when there is nothing to commit.
   * Uses the owner's git identity, adds Signed-off-by, and signs when `config.git.signingKey` is set.
   * `files` is the exact list of paths the commit touches, from `git show --name-only`.
   */
  commitAll(dir: string, message: string): Promise<{ sha: string; diffStat: string; files: string[] } | null>;
  /**
   * Pushes `commitSha` to the MR's source branch with a lease on `baseSha`, never with plain force.
   * Throws when the remote branch is no longer at `baseSha`, and always refuses when `mr.fromFork` is set.
   */
  push(dir: string, mr: MrRef, commitSha: string, baseSha: string): Promise<void>;
  /**
   * Fetches the default branch of a project and creates a fresh detached worktree at its head.
   * Uses the same managed bare clone as checkoutMr. Returns the worktree directory and the sha that was checked out.
   */
  checkoutDefault(project: { id: number; sshUrl: string; defaultBranch: string }): Promise<{ dir: string; sha: string }>;
  /**
   * Creates `branch` on the remote at `commitSha`. Throws when the branch already exists there,
   * and always refuses when `branch` equals `defaultBranch`.
   */
  pushNewBranch(dir: string, sshUrl: string, commitSha: string, branch: string, defaultBranch: string): Promise<void>;
  /** Removes a worktree. Safe to call for a directory that is already gone. */
  remove(dir: string): Promise<void>;
  /** Removes every worktree except the ones in `keep`. Run at startup: a killed handler leaves its worktree behind. */
  sweep(keep: string[]): Promise<void>;
}

// ---------- Approvals ----------

export type Decision = 'approve' | 'reject';

/** The owner's remote control: a Slack DM with buttons. */
export interface Notifier {
  /**
   * Posts the proposal with Approve, Reject, and (for text proposals) Edit buttons. After an Approve tap the DM shows "Working on it" until the outcome arrives.
   * When the proposal already has a DM, redraws that DM with its buttons instead of posting a new one.
   */
  requestApproval(proposal: Proposal): Promise<void>;
  /** Tells the owner how a proposal ended. Updates the original DM when there is one, otherwise posts a new one. */
  reportOutcome(proposal: Proposal): Promise<void>;
  /** Plain DM to the owner, for example "Paused: daily run cap reached". */
  say(text: string): Promise<void>;
  stop(): Promise<void>;
}

/** Callbacks the Slack layer calls into the daemon. */
export interface NotifierHooks {
  /**
   * The owner tapped a button. `editedBody` is set when they edited the text first.
   * Resolves to true when the decision was applied, and to false when the proposal was no longer pending.
   */
  onDecision(proposalId: number, decision: Decision, editedBody?: string): Promise<boolean>;
  /** The owner sent a DM command: "pause", "resume", or "status". Returns the reply text. */
  onCommand(command: 'pause' | 'resume' | 'status'): Promise<string>;
  /**
   * The owner sent any other DM text, which is an instruction. `ts` is the timestamp id of the DM.
   * `channel` is the owner's DM with the bot, where the instruction was written.
   * Returns the acknowledgement text to post.
   */
  onInstruction(text: string, ts: string, channel: string): Promise<string>;
}

// ---------- Wiring ----------

/** Everything handlers and the executor need. Built once in the daemon. */
export interface Deps {
  config: Config;
  store: Store;
  gitlab: Gitlab;
  repos: Repos;
  runAgent: RunAgent;
  slack: SlackReader;
  /** Plain DM to the owner, for an answer that is not a proposal. The text is escaped before it is posted. */
  tell: (text: string) => Promise<void>;
  log: (message: string, extra?: Record<string, unknown>) => void;
}

/** Turns one event into zero or more proposals. Zero means nothing needs doing. */
export type Handler<K extends EventKind> = (
  event: Extract<StandinEvent, { kind: K }>,
  deps: Deps,
) => Promise<ProposalDraft[]>;
