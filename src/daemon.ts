import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as sleep } from 'node:timers/promises';
import { AgentAbortedError, AgentBudgetError, createRunAgent } from './agent.ts';
import { startNotifier } from './approvals/slack.ts';
import { loadConfig } from './config.ts';
import { discard, execute } from './executor.ts';
import { createGitlab } from './gitlab.ts';
import { handleEvent } from './handlers/index.ts';
import { log } from './log.ts';
import { decidePolicy } from './policy.ts';
import { createRepos } from './repos.ts';
import { pollGitlab } from './sources/gitlab.ts';
import { createSlackReader, slackCall } from './slackApi.ts';
import { pollSlack } from './sources/slack.ts';
import { openStore } from './store.ts';
import type {
  Config,
  Decision,
  Deps,
  Notifier,
  Proposal,
  ProposalDraft,
  ProposalStatus,
  StandinEvent,
  Store,
} from './types.ts';

export interface DaemonContext {
  deps: Deps;
  notifier: Notifier;
  handleEvent: (event: StandinEvent, deps: Deps) => Promise<ProposalDraft[]>;
}

const PAUSED = 'paused';
const IDLE_MS = 1000;
// A handler that throws is tried this many times in total before the event is marked failed.
const MAX_EVENT_TRIES = 2;
const MAX_RESULT_CHARS = 500;

function errorText(err: unknown): string {
  const text = err instanceof Error ? err.message : String(err);
  return text.length > MAX_RESULT_CHARS ? `${text.slice(0, MAX_RESULT_CHARS)}...` : text;
}

export function isPaused(store: Store): boolean {
  return store.getCursor(PAUSED) === '1';
}

/** Pauses or resumes. The CLI calls this on the same database, which is how it reaches a running daemon. */
export function setPaused(store: Store, paused: boolean): string {
  store.setCursor(PAUSED, paused ? '1' : '0');
  return paused ? 'Paused. Send "resume" to continue.' : 'Resumed.';
}

export function statusText(store: Store, config: Config): string {
  return [
    isPaused(store) ? 'standin is paused. Send "resume" to continue.' : 'standin is running.',
    `Pending approvals: ${store.listProposals('pending').length}`,
    `Queued events: ${store.countEvents('new')}`,
    `Agent runs in the last day: ${store.agentRunsLastDay()} of ${config.limits.agentRunsPerDay}`,
  ].join('\n');
}

/** Opens the database, creating the state directory private to the owner. */
export function openStateStore(config: Config): Store {
  mkdirSync(config.stateDir, { recursive: true, mode: 0o700 });
  return openStore(join(config.stateDir, 'standin.db'));
}

/**
 * Holds an exclusive lock for the life of the process, so only one daemon runs per state directory.
 * The OS drops the lock when the process dies, so a crash leaves nothing stale.
 * It is its own file because the CLI opens standin.db while the daemon runs.
 */
export function acquireInstanceLock(stateDir: string): () => void {
  mkdirSync(stateDir, { recursive: true, mode: 0o700 });
  const db = new DatabaseSync(join(stateDir, 'daemon.lock'));
  try {
    db.exec('BEGIN EXCLUSIVE');
  } catch {
    db.close();
    throw new Error(`another standin daemon is already running on ${stateDir}`);
  }
  return () => db.close();
}

// Slack being down must not take the daemon down with it.
async function notify(ctx: DaemonContext, what: string, send: () => Promise<void>): Promise<void> {
  try {
    await send();
  } catch (err) {
    ctx.deps.log(`slack notification failed: ${what}`, { error: errorText(err) });
  }
}

async function discardQuietly(proposal: Proposal, ctx: DaemonContext): Promise<void> {
  try {
    await discard(proposal, ctx.deps);
  } catch (err) {
    ctx.deps.log('could not remove worktree', { proposalId: proposal.id, error: errorText(err) });
  }
}

async function report(id: number, ctx: DaemonContext): Promise<void> {
  const fresh = ctx.deps.store.getProposal(id);
  if (fresh) await notify(ctx, `outcome of proposal ${id}`, () => ctx.notifier.reportOutcome(fresh));
}

/** Executes an "approved" proposal and records how it ended. Never throws. */
export async function run(proposal: Proposal, ctx: DaemonContext): Promise<void> {
  const { store, log: logLine } = ctx.deps;
  try {
    let result: string;
    let ok = true;
    try {
      result = await execute(proposal, ctx.deps);
    } catch (err) {
      ok = false;
      result = errorText(err);
    }
    store.transitionProposal(proposal.id, 'approved', ok ? 'executed' : 'failed', result);
    logLine(ok ? 'proposal executed' : 'proposal failed', { id: proposal.id, kind: proposal.kind, result });
    if (!ok) await discardQuietly(proposal, ctx);
    await report(proposal.id, ctx);
  } catch (err) {
    logLine('could not record proposal outcome', { id: proposal.id, error: errorText(err) });
  }
}

/**
 * Stores a draft, then executes it or asks the owner, as the policy says.
 * Returns the status the proposal has when this returns: "executed", "failed", or "pending".
 */
export async function submit(draft: ProposalDraft, eventId: number, ctx: DaemonContext): Promise<ProposalStatus> {
  const { store, config } = ctx.deps;
  // Pause can arrive while the handler runs. A paused daemon may still ask, but it must not act on its own.
  const policy = isPaused(store) ? 'ask' : decidePolicy(draft, config);
  const proposal = store.insertProposal(eventId, draft, policy, policy === 'auto' ? 'approved' : 'pending');
  if (policy === 'auto') await run(proposal, ctx);
  else await ask(proposal, ctx);
  return store.getProposal(proposal.id)?.status ?? 'failed';
}

async function ask(proposal: Proposal, ctx: DaemonContext): Promise<void> {
  const { store } = ctx.deps;
  try {
    await ctx.notifier.requestApproval(proposal);
  } catch (err) {
    // Without the DM the owner can never decide, so the proposal must not stay pending forever.
    const reason = `could not ask for approval: ${errorText(err)}`;
    store.transitionProposal(proposal.id, 'pending', 'failed', reason);
    ctx.deps.log('proposal failed', { id: proposal.id, kind: proposal.kind, result: reason });
    await discardQuietly(proposal, ctx);
  }
}

/**
 * Submits the drafts of one event in order.
 * A thread reply says what the fix did, so it must not post on its own ahead of the push it describes:
 * when the event also produced a push, a reply runs by policy only after that push ended "executed".
 * A push that failed, was rejected, or still waits for the owner sends the replies to the owner too.
 */
export async function submitAll(drafts: ProposalDraft[], eventId: number, ctx: DaemonContext): Promise<void> {
  const hasPush = drafts.some((draft) => draft.kind === 'mr_push_fix');
  let pushExecuted = false;
  for (const draft of drafts) {
    const isThreadReply = draft.kind === 'gitlab_note' && draft.payload.discussionId !== null;
    const hold = isThreadReply && hasPush && !pushExecuted;
    const status = await submit(hold ? { ...draft, needsApproval: true } : draft, eventId, ctx);
    if (draft.kind === 'mr_push_fix') pushExecuted = status === 'executed';
  }
}

/** Applies the owner's decision. Returns false when the proposal was not pending, so nothing was applied. */
export async function onDecision(
  id: number,
  decision: Decision,
  editedBody: string | undefined,
  ctx: DaemonContext,
): Promise<boolean> {
  const { store } = ctx.deps;
  const proposal = store.getProposal(id);
  if (!proposal) {
    ctx.deps.log('decision for unknown proposal', { id });
    return false;
  }
  // A second tap or a tap on an old message finds the proposal already decided.
  if (proposal.status !== 'pending') return false;

  if (decision === 'reject') {
    if (!store.transitionProposal(id, 'pending', 'rejected')) return false;
    await discardQuietly(proposal, ctx);
    await report(id, ctx);
    return true;
  }

  if (editedBody !== undefined) store.setProposalBody(id, editedBody);
  if (!store.transitionProposal(id, 'pending', 'approved')) return false;
  const approved = store.getProposal(id);
  if (approved) await run(approved, ctx);
  return true;
}

export async function onCommand(command: 'pause' | 'resume' | 'status', ctx: DaemonContext): Promise<string> {
  const { store, config } = ctx.deps;
  if (command === 'pause') return setPaused(store, true);
  if (command === 'resume') return setPaused(store, false);
  return statusText(store, config);
}

const COMMAND_HINT = 'Other commands: pause, resume, status.';

/**
 * Queues a DM instruction from the owner. The Slack layer already verified the sender.
 * Slack can deliver one DM twice, so the DM timestamp is the dedupe key. Returns the acknowledgement to post.
 */
export async function onInstruction(text: string, ts: string, ctx: DaemonContext): Promise<string> {
  const { store } = ctx.deps;
  if (store.insertEvent('owner_instruction', `dm:${ts}`, { text, ts }) === null) return 'Already working on that one.';
  ctx.deps.log('instruction queued', { ts });
  if (isPaused(store)) return 'Queued, but standin is paused. Send "resume" and I will start on it.';
  return `On it. I will ask you before anything is sent or pushed.\n${COMMAND_HINT}`;
}

async function pauseForBudget(ctx: DaemonContext): Promise<void> {
  const { store, config } = ctx.deps;
  if (isPaused(store)) return;
  setPaused(store, true);
  ctx.deps.log('paused: daily run cap reached');
  await notify(ctx, 'daily run cap', () =>
    ctx.notifier.say(
      `Paused: the daily cap of ${config.limits.agentRunsPerDay} agent runs was reached. Send "resume" to continue.`,
    ),
  );
}

/** Cleans up after a crash. Runs once, before any new work starts. */
export async function recover(ctx: DaemonContext): Promise<void> {
  const { store } = ctx.deps;
  // An event with proposals was already submitting drafts, so its actions may have run. Running it again would repeat them.
  const interrupted = store.failInterruptedEvents('interrupted by restart');
  // What is still "processing" was interrupted inside its handler, before any action, and is safe to run again.
  store.requeueProcessingEvents();
  for (const proposal of store.listProposals('approved')) {
    // The push or post may already have happened before the crash, so running it again is not safe.
    if (!store.transitionProposal(proposal.id, 'approved', 'failed', 'interrupted by restart')) continue;
    await discardQuietly(proposal, ctx);
    await report(proposal.id, ctx);
  }
  for (const proposal of store.listProposals('pending')) {
    if (proposal.slackTs) {
      // A tap may have removed the buttons without reaching the store. Put them back.
      // A Slack error here is only logged: the owner can still decide this proposal once the DM is redrawn.
      await notify(ctx, `approval request for proposal ${proposal.id}`, () => ctx.notifier.requestApproval(proposal));
      continue;
    }
    // The crash came before the DM was stored, so the owner has no buttons for it. Its event was failed above.
    if (!store.transitionProposal(proposal.id, 'pending', 'failed', 'interrupted by restart')) continue;
    await discardQuietly(proposal, ctx);
  }
  for (const event of interrupted) {
    ctx.deps.log('event failed', { id: event.id, kind: event.kind, error: 'interrupted by restart' });
    await notify(ctx, 'event failure', () =>
      ctx.notifier.say(
        `Could not finish ${event.kind} for ${describeEvent(event)}: interrupted by restart. Some of its actions may not have run.`,
      ),
    );
  }
  // A handler killed mid-run never reached its "finally". Only a pending push or a pending new MR still needs its worktree.
  const keep = store.listProposals('pending').flatMap((p) => {
    if (p.kind === 'mr_push_fix') return [p.payload.worktree];
    if (p.kind === 'mr_open' && p.payload.worktree !== null) return [p.payload.worktree];
    return [];
  });
  try {
    await ctx.deps.repos.sweep(keep);
  } catch (err) {
    ctx.deps.log('could not sweep worktrees', { error: errorText(err) });
  }
}

/** Names the item an event is about, so a failure DM tells the owner what to handle by hand. */
function describeEvent(event: StandinEvent): string {
  switch (event.kind) {
    case 'review_requested':
    case 'mr_feedback':
    case 'mr_pipeline_failed': {
      const { mr } = event.payload;
      return `${mr.projectPath}!${mr.iid} ${mr.webUrl}`;
    }
    case 'gitlab_mention': {
      const { todo } = event.payload;
      return `${todo.projectPath}${todo.targetType === 'MergeRequest' ? '!' : '#'}${todo.iid} ${todo.targetUrl}`;
    }
    case 'slack_mention': {
      const { mention } = event.payload;
      return `#${mention.channelName} ${mention.permalink}`;
    }
    case 'owner_instruction': {
      const text = event.payload.text.replace(/\s+/g, ' ').trim();
      return `your instruction "${text.length > 120 ? `${text.slice(0, 117)}...` : text}"`;
    }
  }
}

/** Handles at most one queued event. Returns false when there was nothing to do. Never throws. */
export async function workOnce(ctx: DaemonContext): Promise<boolean> {
  const { store } = ctx.deps;
  try {
    if (isPaused(store)) return false;
    const event = store.claimNextEvent();
    if (!event) return false;

    const fail = async (err: unknown): Promise<void> => {
      const message = errorText(err);
      store.finishEvent(event.id, 'failed', message);
      ctx.deps.log('event failed', { id: event.id, kind: event.kind, error: message });
      await notify(ctx, 'event failure', () => ctx.notifier.say(`Could not handle ${event.kind} for ${describeEvent(event)}: ${message}`));
    };

    let drafts: ProposalDraft[];
    try {
      drafts = await ctx.handleEvent(event, ctx.deps);
    } catch (err) {
      if (err instanceof AgentAbortedError) {
        // Shutdown killed the run. The event stays "processing", and the next start puts it back in the queue.
        return false;
      }
      if (err instanceof AgentBudgetError) {
        // The event did not fail, it only has to wait. The worker is serial, so it is the only "processing" one.
        store.requeueProcessingEvents();
        await pauseForBudget(ctx);
      } else if (event.attempts + 1 < MAX_EVENT_TRIES) {
        // Most handler errors are transient: a network blip, a git timeout, a model run that returned bad output.
        store.retryEvent(event.id);
        ctx.deps.log('event failed, will retry', { id: event.id, kind: event.kind, error: errorText(err) });
      } else {
        await fail(err);
      }
      return true;
    }
    // Only the handler is retried. Once drafts are being submitted, actions may already have run.
    try {
      await submitAll(drafts, event.id, ctx);
      store.finishEvent(event.id, 'done');
    } catch (err) {
      await fail(err);
    }
    return true;
  } catch (err) {
    ctx.deps.log('worker error', { error: errorText(err) });
    return false;
  }
}

/**
 * Wraps a source poll so it can be called from a timer: it skips while paused or while the
 * previous call is still running, and it never throws.
 */
export function createPoller(
  name: string,
  poll: (deps: Deps) => Promise<number>,
  ctx: DaemonContext,
): () => Promise<void> {
  let busy = false;
  return async () => {
    if (busy) return;
    busy = true;
    try {
      if (isPaused(ctx.deps.store)) return;
      await poll(ctx.deps);
    } catch (err) {
      if (err instanceof AgentBudgetError) await pauseForBudget(ctx);
      else ctx.deps.log(`${name} poll failed`, { error: errorText(err) });
    } finally {
      busy = false;
    }
  };
}

export async function runDaemon(): Promise<void> {
  const config = loadConfig();
  // Before the store and the notifier: a second daemon would recover the first one's live state and split its Slack taps.
  const unlock = acquireInstanceLock(config.stateDir);
  const store = openStateStore(config);
  const stopping = new AbortController();
  // Slack can deliver a tap while startup is still running. Hooks wait until recovery is done.
  const ready = Promise.withResolvers<DaemonContext>();
  const deps: Deps = {
    config,
    store,
    gitlab: createGitlab(config, log),
    repos: createRepos(config),
    // Shutdown kills the in-flight claude child instead of waiting minutes for it.
    runAgent: createRunAgent(config, store, { signal: stopping.signal }),
    // The owner's user token reads Slack: mention search, threads, and channel and people lookups.
    slack: createSlackReader(slackCall(config.slack.userToken), config.slack.ownerUserId),
    // say() escapes mrkdwn itself, so model text in an answer cannot render as a mention or a link.
    tell: (text) => ready.promise.then((ctx) => ctx.notifier.say(text)),
    log,
  };

  const inflight = new Set<Promise<unknown>>();
  const track = <T>(work: Promise<T>): Promise<T> => {
    inflight.add(work);
    work.catch(() => {}).finally(() => inflight.delete(work));
    return work;
  };

  const notifier = await startNotifier(config, store, {
    onDecision: (id, decision, editedBody) =>
      track(ready.promise.then((ctx) => onDecision(id, decision, editedBody, ctx))),
    onCommand: (command) => ready.promise.then((ctx) => onCommand(command, ctx)),
    onInstruction: (text, ts) => ready.promise.then((ctx) => onInstruction(text, ts, ctx)),
  });
  const ctx: DaemonContext = { deps, notifier, handleEvent };
  await recover(ctx);
  ready.resolve(ctx);

  const gitlabPoll = createPoller('gitlab', pollGitlab, ctx);
  const slackPoll = createPoller('slack', pollSlack, ctx);
  const timers = [
    setInterval(() => void track(gitlabPoll()), config.poll.gitlabSeconds * 1000),
    setInterval(() => void track(slackPoll()), config.poll.slackSeconds * 1000),
  ];
  void track(gitlabPoll());
  void track(slackPoll());

  const worker = (async () => {
    while (!stopping.signal.aborted) {
      if (await workOnce(ctx)) continue;
      await sleep(IDLE_MS, undefined, { signal: stopping.signal }).catch(() => {});
    }
  })();

  log('standin started', { stateDir: config.stateDir, paused: isPaused(store) });

  await new Promise<void>((resolve) => {
    process.once('SIGINT', resolve);
    process.once('SIGTERM', resolve);
  });

  log('standin stopping');
  for (const timer of timers) clearInterval(timer);
  stopping.abort();
  // Aborting killed any running claude child, so the worker returns quickly. An event it was handling stays
  // "processing" and the next start recovers it. The worker finishes first because it may still need the notifier.
  await worker;
  await notifier.stop();
  await Promise.allSettled([...inflight]);
  store.close();
  unlock();
  log('standin stopped');
}
