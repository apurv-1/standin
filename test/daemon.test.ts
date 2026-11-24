import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, test } from 'node:test';
import { AgentAbortedError, AgentBudgetError } from '../src/agent.ts';
import type { DaemonContext } from '../src/daemon.ts';
import {
  acquireInstanceLock,
  createPoller,
  isPaused,
  onCommand,
  onDecision,
  onInstruction,
  openStateStore,
  recover,
  run,
  setPaused,
  submit,
  submitAll,
  workOnce,
} from '../src/daemon.ts';
import type { Config, Deps, Gitlab, GitlabTodo, MrRef, Notifier, ProposalDraft, Repos } from '../src/types.ts';

const mr: MrRef = {
  projectId: 7,
  projectPath: 'group/repo',
  iid: 12,
  title: 'Add retries',
  webUrl: 'https://gitlab.example/group/repo/-/merge_requests/12',
  sourceBranch: 'feature/retries',
  targetBranch: 'main',
  headSha: 'aaaaaaaaaaaa',
  author: 'owner',
  sshUrl: 'git@gitlab.example:group/repo.git',
  fromFork: false,
  open: true,
};

const todo: GitlabTodo = {
  id: 55,
  action: 'mentioned',
  targetType: 'Issue',
  projectId: 7,
  projectPath: 'group/repo',
  iid: 3,
  targetTitle: 'Flaky test',
  targetUrl: 'https://gitlab.example/group/repo/-/issues/3',
  author: 'someone',
  body: '@owner can you look?',
};

function noteDraft(body = 'Looking now'): ProposalDraft {
  return {
    kind: 'gitlab_note',
    subject: 'gitlab:group/repo#3',
    title: 'Reply to a mention',
    summary: 'A short answer',
    url: todo.targetUrl,
    payload: { target: { projectId: 7, kind: 'issues', iid: 3 }, discussionId: null, todoId: null, body },
  };
}

function fixDraft(): ProposalDraft {
  return {
    kind: 'mr_push_fix',
    subject: 'gitlab:group/repo!12',
    title: 'Fix for 1 comment',
    summary: 'Renamed the variable',
    url: mr.webUrl,
    payload: {
      mr,
      worktree: '/tmp/standin-test/wt',
      commitSha: 'cccccccccccc',
      baseSha: 'aaaaaaaaaaaa',
      commitMessage: 'fix: rename',
      diffStat: '1 file changed',
    },
  };
}

const FOOTER = '\n\n_[Drafted with AI assistant]_';

function threadReplyDraft(body = 'Renamed.'): ProposalDraft {
  return {
    kind: 'gitlab_note',
    subject: 'gitlab:group/repo!12',
    title: 'Reply in a review thread on !12',
    summary: body,
    url: mr.webUrl,
    payload: { target: { projectId: 7, kind: 'merge_requests', iid: 12 }, discussionId: 'd1', todoId: null, body },
  };
}

const cleanups: Array<() => void> = [];
afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup();
});

function setup(policy: 'auto' | 'ask' = 'ask') {
  const stateDir = mkdtempSync(join(tmpdir(), 'standin-daemon-'));
  const config = {
    stateDir,
    policy: {
      mr_push_fix: policy,
      mr_approve: policy,
      mr_review_comments: policy,
      gitlab_note: policy,
      slack_reply: policy,
      mr_open: 'ask',
    },
    limits: { agentRunsPerDay: 40, fixAttemptsPerMr: 2, runBudgetUsd: 1 },
  } as Config;
  const store = openStateStore(config);
  // Proposals reference an event row, so event 1 exists and is already finished.
  store.insertEvent('gitlab_mention', 'todo:seed', { todo });
  store.finishEvent(store.claimNextEvent()?.id ?? 0, 'done');
  cleanups.push(() => {
    store.close();
    rmSync(stateDir, { recursive: true, force: true });
  });

  const calls: string[] = [];
  const fakeGitlab: Partial<Gitlab> = {
    getMr: async () => mr,
    createNote: async (_target, body) => {
      calls.push(`createNote ${body}`);
    },
    replyToThread: async (_target, discussionId, body) => {
      calls.push(`replyToThread ${discussionId} ${body}`);
    },
  };
  const gitlab = fakeGitlab as Gitlab;
  const fakeRepos: Partial<Repos> = {
    push: async () => {
      calls.push('push');
    },
    remove: async (dir) => {
      calls.push(`remove ${dir}`);
    },
    sweep: async (keep) => {
      calls.push(`sweep ${keep.join(',')}`);
    },
  };
  const repos = fakeRepos as Repos;
  const notifier: Notifier = {
    requestApproval: async (proposal) => {
      calls.push(`ask ${proposal.id} ${proposal.status}`);
    },
    reportOutcome: async (proposal) => {
      calls.push(`outcome ${proposal.id} ${proposal.status} ${proposal.result}`);
    },
    say: async (text) => {
      calls.push(`say ${text}`);
    },
    stop: async () => {},
  };
  const fakeDeps: Partial<Deps> = { config, store, gitlab, repos, log: () => {} };
  const deps = fakeDeps as Deps;
  const ctx: DaemonContext = { deps, notifier, handleEvent: async () => [] };
  return { ctx, store, calls, gitlab, notifier };
}

test('submit with policy "auto" executes right away and reports the outcome', async () => {
  const { ctx, store, calls } = setup('auto');
  assert.equal(await submit(noteDraft(), 1, ctx), 'executed');
  assert.deepEqual(calls, [`createNote Looking now${FOOTER}`, 'outcome 1 executed Posted the comment']);
  assert.equal(store.getProposal(1)?.policy, 'auto');
});

test('submit with policy "ask" stores a pending proposal and asks without executing', async () => {
  const { ctx, store, calls } = setup('ask');
  assert.equal(await submit(noteDraft(), 1, ctx), 'pending');
  assert.deepEqual(calls, ['ask 1 pending']);
  assert.equal(store.getProposal(1)?.status, 'pending');
});

test('submit asks when the handler has doubts, even under "auto"', async () => {
  const { ctx, calls } = setup('auto');
  await submit({ ...noteDraft(), needsApproval: true }, 1, ctx);
  assert.deepEqual(calls, ['ask 1 pending']);
});

test('submit fails the proposal and removes the worktree when the approval DM cannot be sent', async () => {
  const { ctx, store, calls, notifier } = setup('ask');
  notifier.requestApproval = async () => {
    throw new Error('slack is down');
  };
  assert.equal(await submit(fixDraft(), 1, ctx), 'failed');
  assert.deepEqual(calls, ['remove /tmp/standin-test/wt']);
  const stored = store.getProposal(1);
  assert.equal(stored?.status, 'failed');
  assert.match(stored?.result ?? '', /could not ask for approval: slack is down/);
});

test('run records a failure, removes the worktree, and does not throw', async () => {
  const { ctx, store, calls, gitlab } = setup();
  gitlab.getMr = async () => ({ ...mr, headSha: 'bbbbbbbbbbbb' });
  const proposal = store.insertProposal(1, fixDraft(), 'auto', 'approved');
  await run(proposal, ctx);
  assert.equal(store.getProposal(proposal.id)?.status, 'failed');
  assert.deepEqual(calls, [
    'remove /tmp/standin-test/wt',
    'remove /tmp/standin-test/wt',
    'outcome 1 failed branch moved since the fix was prepared',
  ]);
});

test('a double approve executes once', async () => {
  const { ctx, store, calls } = setup('ask');
  await submit(noteDraft(), 1, ctx);
  const applied = await Promise.all([onDecision(1, 'approve', undefined, ctx), onDecision(1, 'approve', undefined, ctx)]);
  assert.deepEqual(applied, [true, false]);
  assert.equal(await onDecision(1, 'approve', undefined, ctx), false);
  assert.deepEqual(calls, ['ask 1 pending', `createNote Looking now${FOOTER}`, 'outcome 1 executed Posted the comment']);
  assert.equal(store.getProposal(1)?.status, 'executed');
});

test('approve uses the edited body', async () => {
  const { ctx, store, calls } = setup('ask');
  await submit(noteDraft(), 1, ctx);
  await onDecision(1, 'approve', 'My own words', ctx);
  assert.deepEqual(calls.slice(1), [`createNote My own words${FOOTER}`, 'outcome 1 executed Posted the comment']);
  const stored = store.getProposal(1);
  assert.equal(stored?.kind === 'gitlab_note' ? stored.payload.body : null, 'My own words');
});

test('reject discards the worktree, reports, and blocks a later approve', async () => {
  const { ctx, store, calls } = setup('ask');
  await submit(fixDraft(), 1, ctx);
  assert.equal(await onDecision(1, 'reject', undefined, ctx), true);
  assert.equal(await onDecision(1, 'approve', undefined, ctx), false);
  assert.deepEqual(calls, ['ask 1 pending', 'remove /tmp/standin-test/wt', 'outcome 1 rejected null']);
  assert.equal(store.getProposal(1)?.status, 'rejected');
});

test('a decision for an unknown proposal is ignored', async () => {
  const { ctx, calls } = setup('ask');
  assert.equal(await onDecision(99, 'approve', undefined, ctx), false);
  assert.deepEqual(calls, []);
});

test('startup recovery fails "approved" proposals without executing them and requeues events', async () => {
  const { ctx, store, calls } = setup('ask');
  store.insertEvent('gitlab_mention', 'todo:55', { todo });
  assert.equal(store.claimNextEvent()?.status, 'processing');
  const interrupted = store.insertProposal(1, fixDraft(), 'auto', 'approved');
  const waiting = store.insertProposal(1, noteDraft(), 'ask', 'pending');
  store.setProposalSlackMessage(waiting.id, 'D1', '111.222');

  await recover(ctx);

  // The waiting proposal is asked again, because a tap may have removed its buttons without reaching the store.
  assert.deepEqual(calls, ['remove /tmp/standin-test/wt', 'outcome 1 failed interrupted by restart', 'ask 2 pending', 'sweep ']);
  assert.equal(store.getProposal(interrupted.id)?.status, 'failed');
  assert.equal(store.getProposal(waiting.id)?.status, 'pending');
  assert.equal(store.claimNextEvent()?.dedupeKey, 'todo:55');
});

test('startup recovery keeps a pending proposal when its DM cannot be redrawn', async () => {
  const { ctx, store, notifier } = setup('ask');
  const waiting = store.insertProposal(1, fixDraft(), 'ask', 'pending');
  store.setProposalSlackMessage(waiting.id, 'D1', '111.222');
  notifier.requestApproval = async () => {
    throw new Error('slack is down');
  };

  await recover(ctx);

  assert.equal(store.getProposal(waiting.id)?.status, 'pending');
});

test('startup recovery fails a pending proposal that never got a DM and removes its worktree', async () => {
  const { ctx, store, calls } = setup('ask');
  const orphan = store.insertProposal(1, fixDraft(), 'ask', 'pending');

  await recover(ctx);

  assert.deepEqual(calls, ['remove /tmp/standin-test/wt', 'sweep ']);
  assert.equal(store.getProposal(orphan.id)?.status, 'failed');
  assert.equal(store.getProposal(orphan.id)?.result, 'interrupted by restart');
});

test('pause, resume, and status', async () => {
  const { ctx, store } = setup('ask');
  store.insertProposal(1, noteDraft(), 'ask', 'pending');
  store.recordAgentRun('review', 0.1);

  assert.equal(
    await onCommand('status', ctx),
    ['standin is running.', 'Pending approvals: 1', 'Queued events: 0', 'Agent runs in the last day: 1 of 40'].join('\n'),
  );
  assert.match(await onCommand('pause', ctx), /^Paused/);
  assert.equal(isPaused(store), true);
  assert.match(await onCommand('status', ctx), /^standin is paused/);
  assert.equal(await onCommand('resume', ctx), 'Resumed.');
  assert.equal(isPaused(store), false);
});

test('the worker handles one event at a time and submits its drafts', async () => {
  const { ctx, store, calls } = setup('auto');
  const seen: string[] = [];
  ctx.handleEvent = async (event) => {
    seen.push(event.dedupeKey);
    return [noteDraft(`Answer for ${event.dedupeKey}`)];
  };
  const poll = createPoller('gitlab', async () => {
    store.insertEvent('gitlab_mention', 'todo:1', { todo });
    store.insertEvent('gitlab_mention', 'todo:2', { todo });
    return 2;
  }, ctx);
  await poll();
  assert.match(await onCommand('status', ctx), /Queued events: 2/);

  assert.equal(await workOnce(ctx), true);
  assert.deepEqual(seen, ['todo:1']);
  assert.match(await onCommand('status', ctx), /Queued events: 1/);
  assert.equal(await workOnce(ctx), true);
  assert.equal(await workOnce(ctx), false);
  assert.deepEqual(seen, ['todo:1', 'todo:2']);
  assert.deepEqual(calls, [
    `createNote Answer for todo:1${FOOTER}`,
    'outcome 1 executed Posted the comment',
    `createNote Answer for todo:2${FOOTER}`,
    'outcome 2 executed Posted the comment',
  ]);
});

test('the worker does nothing while paused', async () => {
  const { ctx, store } = setup('auto');
  store.insertEvent('gitlab_mention', 'todo:1', { todo });
  await onCommand('pause', ctx);
  assert.equal(await workOnce(ctx), false);
  await onCommand('resume', ctx);
  assert.equal(await workOnce(ctx), true);
});

test('a handler error is retried once, then fails the event and tells the owner once', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('gitlab_mention', 'todo:1', { todo });
  const attempts: number[] = [];
  ctx.handleEvent = async (event) => {
    attempts.push(event.attempts);
    throw new Error('model returned nonsense');
  };
  assert.equal(await workOnce(ctx), true);
  // The first failure is silent and the event is back in the queue.
  assert.deepEqual(calls, []);
  assert.equal(store.countEvents('new'), 1);

  assert.equal(await workOnce(ctx), true);
  assert.deepEqual(attempts, [0, 1]);
  assert.deepEqual(calls, ['say Could not handle gitlab_mention for group/repo#3 https://gitlab.example/group/repo/-/issues/3: model returned nonsense']);
  assert.equal(store.countEvents('failed'), 1);
  assert.equal(await workOnce(ctx), false);
  assert.equal(calls.length, 1);
});

test('a transient handler error succeeds on the second try without telling the owner', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('gitlab_mention', 'todo:1', { todo });
  let tries = 0;
  ctx.handleEvent = async () => {
    tries += 1;
    if (tries === 1) throw new Error('network blip');
    return [noteDraft()];
  };
  assert.equal(await workOnce(ctx), true);
  assert.equal(await workOnce(ctx), true);
  assert.deepEqual(calls, [`createNote Looking now${FOOTER}`, 'outcome 1 executed Posted the comment']);
  assert.equal(store.countEvents('failed'), 0);
});

test('a run killed by shutdown leaves the event "processing" for startup recovery', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('gitlab_mention', 'todo:1', { todo });
  ctx.handleEvent = async () => {
    throw new AgentAbortedError('standin is stopping');
  };
  assert.equal(await workOnce(ctx), false);
  assert.deepEqual(calls, []);
  assert.equal(store.countEvents('processing'), 1);

  await recover(ctx);
  const event = store.claimNextEvent();
  assert.equal(event?.dedupeKey, 'todo:1');
  // The shutdown did not use up a try.
  assert.equal(event?.attempts, 0);
});

test('thread replies post on their own only after the push of the same event executed', async () => {
  const { ctx, calls } = setup('auto');
  await submitAll([fixDraft(), threadReplyDraft()], 1, ctx);
  assert.deepEqual(calls, [
    'push',
    'remove /tmp/standin-test/wt',
    'outcome 1 executed Pushed cccccccc to feature/retries',
    `replyToThread d1 Renamed.${FOOTER}`,
    'outcome 2 executed Replied in the thread',
  ]);
});

test('thread replies wait for the owner when the push failed or is itself waiting', async () => {
  const failed = setup('auto');
  failed.gitlab.getMr = async () => ({ ...mr, headSha: 'bbbbbbbbbbbb' });
  await submitAll([fixDraft(), threadReplyDraft()], 1, failed.ctx);
  assert.equal(failed.store.getProposal(1)?.status, 'failed');
  assert.equal(failed.store.getProposal(2)?.status, 'pending');
  assert.equal(failed.calls.at(-1), 'ask 2 pending');
  assert.ok(!failed.calls.some((call) => call.startsWith('replyToThread')));

  const waiting = setup('auto');
  await submitAll([{ ...fixDraft(), needsApproval: true }, threadReplyDraft()], 1, waiting.ctx);
  assert.deepEqual(waiting.calls, ['ask 1 pending', 'ask 2 pending']);

  // A reply listed before the push is held too, and a top-level note is not a thread reply.
  const early = setup('auto');
  await submitAll([threadReplyDraft(), noteDraft()], 1, early.ctx);
  assert.equal(early.store.getProposal(1)?.status, 'executed');
  const reordered = setup('auto');
  await submitAll([threadReplyDraft(), fixDraft(), noteDraft()], 1, reordered.ctx);
  assert.equal(reordered.store.getProposal(1)?.status, 'pending');
  assert.equal(reordered.store.getProposal(2)?.status, 'executed');
  assert.equal(reordered.store.getProposal(3)?.status, 'executed');
});

test('the run cap pauses the daemon and keeps the event for later', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('gitlab_mention', 'todo:1', { todo });
  ctx.handleEvent = async () => {
    throw new AgentBudgetError('daily run cap reached');
  };
  assert.equal(await workOnce(ctx), true);
  assert.equal(isPaused(store), true);
  assert.equal(calls.length, 1);
  assert.match(calls[0] ?? '', /^say Paused: the daily cap of 40 agent runs was reached\. Send "resume" to continue\.$/);

  ctx.handleEvent = async () => [];
  assert.equal(await workOnce(ctx), false);
  await onCommand('resume', ctx);
  assert.equal(await workOnce(ctx), true);
});

test('a poll never overlaps itself, is skipped while paused, and survives errors', async () => {
  const { ctx, calls } = setup('auto');
  let started = 0;
  let release: () => void = () => {};
  const slow = createPoller('gitlab', () => {
    started += 1;
    return new Promise<number>((resolve) => {
      release = () => resolve(0);
    });
  }, ctx);
  const first = slow();
  await slow();
  assert.equal(started, 1);
  release();
  await first;

  await onCommand('pause', ctx);
  await slow();
  assert.equal(started, 1);
  await onCommand('resume', ctx);

  const failing = createPoller('slack', async () => {
    throw new Error('network');
  }, ctx);
  await failing();
  assert.deepEqual(calls, []);

  const capped = createPoller('slack', async () => {
    throw new AgentBudgetError('daily run cap reached');
  }, ctx);
  await capped();
  assert.equal(isPaused(ctx.deps.store), true);
  assert.equal(calls.length, 1);
});

test('startup recovery fails an event that was already submitting drafts instead of running it again', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('review_requested', 'review:group/repo!12@aaa', { mr });
  const event = store.claimNextEvent();
  assert.ok(event);
  // The crash came after the first draft was stored and executed, before the event was finished.
  store.insertProposal(event.id, noteDraft(), 'auto', 'executed');
  let handled = 0;
  ctx.handleEvent = async () => {
    handled += 1;
    return [];
  };

  await recover(ctx);

  assert.deepEqual(calls, [
    `say Could not finish review_requested for group/repo!12 ${mr.webUrl}: interrupted by restart. Some of its actions may not have run.`,
    'sweep ',
  ]);
  assert.equal(store.countEvents('failed'), 1);
  assert.equal(await workOnce(ctx), false);
  assert.equal(handled, 0);
});

test('startup recovery sweeps worktrees and keeps only the one of a pending push', async () => {
  const { ctx, store, calls } = setup('ask');
  for (const draft of [fixDraft(), noteDraft()]) {
    const pending = store.insertProposal(1, draft, 'ask', 'pending');
    store.setProposalSlackMessage(pending.id, 'D1', `${pending.id}.0`);
  }
  store.insertProposal(1, fixDraft(), 'ask', 'rejected');

  await recover(ctx);

  assert.deepEqual(calls, ['ask 1 pending', 'ask 2 pending', 'sweep /tmp/standin-test/wt']);
});

function openMrDraft(worktree: string | null): ProposalDraft {
  return {
    kind: 'mr_open',
    subject: 'gitlab:group/repo:standin/x',
    title: 'Open MR in group/repo',
    summary: 'You asked for it',
    url: 'https://gitlab.example/group/repo',
    payload: {
      projectId: 7,
      projectPath: 'group/repo',
      sshUrl: mr.sshUrl,
      sourceBranch: 'standin/x',
      targetBranch: 'main',
      title: 'chore: x',
      description: 'x',
      worktree,
      commitSha: worktree === null ? null : 'cccccccccccc',
      diffStat: worktree === null ? null : '1 file changed',
    },
  };
}

test('startup recovery keeps the worktree of a pending new MR, and a rejected one loses it', async () => {
  const { ctx, store, calls } = setup('ask');
  for (const draft of [openMrDraft('/tmp/standin-test/new'), openMrDraft(null)]) {
    const pending = store.insertProposal(1, draft, 'ask', 'pending');
    store.setProposalSlackMessage(pending.id, 'D1', `${pending.id}.0`);
  }
  await recover(ctx);
  assert.deepEqual(calls, ['ask 1 pending', 'ask 2 pending', 'sweep /tmp/standin-test/new']);

  calls.length = 0;
  assert.equal(await onDecision(1, 'reject', undefined, ctx), true);
  assert.equal(await onDecision(2, 'reject', undefined, ctx), true);
  assert.deepEqual(calls, ['remove /tmp/standin-test/new', 'outcome 1 rejected null', 'outcome 2 rejected null']);
});

test('an instruction is queued once per DM, also while paused, and the worker hands it to the handler', async () => {
  const { ctx, store } = setup('ask');
  assert.match(await onInstruction('tell Priya I am late', '1700000000.000100', 'D0OWNER', ctx), /^On it\.$/);
  // Slack delivers a DM again after a reconnect.
  assert.equal(await onInstruction('tell Priya I am late', '1700000000.000100', 'D0OWNER', ctx), 'Already working on that one.');
  assert.equal(store.countEvents('new'), 1);

  await onCommand('pause', ctx);
  assert.match(await onInstruction('open an MR', '1700000002.000100', 'D0OWNER', ctx), /paused.*resume/);
  assert.equal(store.countEvents('new'), 2);
  await onCommand('resume', ctx);

  const seen: unknown[] = [];
  ctx.handleEvent = async (event) => {
    seen.push([event.kind, event.dedupeKey, event.payload]);
    return [];
  };
  assert.equal(await workOnce(ctx), true);
  assert.deepEqual(seen, [['owner_instruction', 'dm:1700000000.000100', { text: 'tell Priya I am late', ts: '1700000000.000100', channel: 'D0OWNER' }]]);
});

test('an instruction draft waits for the owner under an "auto" policy', async () => {
  const { ctx, store, calls } = setup('auto');
  const draft: ProposalDraft = {
    kind: 'slack_reply',
    subject: 'slack:C9:1.2',
    title: 'Message to #backend',
    summary: 'You asked',
    url: '',
    payload: { channelId: 'C9', channelName: '#backend', threadTs: null, body: 'Deploy is done' },
    needsApproval: true,
  };
  assert.equal(await submit(draft, 1, ctx), 'pending');
  assert.deepEqual(calls, ['ask 1 pending']);
  assert.equal(store.getProposal(1)?.policy, 'ask');
});

test('the failure DM quotes the instruction the event was about', async () => {
  const { ctx, store, calls } = setup('ask');
  store.insertEvent('owner_instruction', 'dm:1.2', { text: 'rename  FOO\nto BAR', ts: '1.2' });
  ctx.handleEvent = async () => {
    throw new Error('timed out');
  };
  await workOnce(ctx);
  await workOnce(ctx);
  assert.deepEqual(calls, ['say Could not handle owner_instruction for your instruction "rename FOO to BAR": timed out']);
});

test('a pause that arrives while the handler runs turns an auto action into a question', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('gitlab_mention', 'todo:1', { todo });
  ctx.handleEvent = async () => {
    setPaused(store, true);
    return [fixDraft()];
  };

  assert.equal(await workOnce(ctx), true);
  assert.deepEqual(calls, ['ask 1 pending']);
  assert.equal(store.getProposal(1)?.policy, 'ask');

  // The owner's own tap is an explicit decision, so it still executes while paused.
  assert.equal(await onDecision(1, 'approve', undefined, ctx), true);
  assert.deepEqual(calls.slice(1), ['push', 'remove /tmp/standin-test/wt', 'outcome 1 executed Pushed cccccccc to feature/retries']);
});

test('the failure DM names the MR or the Slack message the event was about', async () => {
  const { ctx, store, calls } = setup('auto');
  store.insertEvent('mr_feedback', 'feedback:group/repo!12:1', { mr, threads: [] });
  store.insertEvent('slack_mention', 'slack:C1:1.2', {
    mention: { channelId: 'C1', channelName: 'team', ts: '1.2', threadTs: '1.2', user: 'Ann', text: 'hi', permalink: 'https://slack.example/p1' },
  });
  ctx.handleEvent = async () => {
    throw new Error('timed out');
  };
  for (let i = 0; i < 4; i += 1) await workOnce(ctx);
  assert.deepEqual(calls, [
    `say Could not handle mr_feedback for group/repo!12 ${mr.webUrl}: timed out`,
    'say Could not handle slack_mention for #team https://slack.example/p1: timed out',
  ]);
});

test('only one daemon can hold the instance lock of a state directory', () => {
  const stateDir = mkdtempSync(join(tmpdir(), 'standin-lock-'));
  cleanups.push(() => rmSync(stateDir, { recursive: true, force: true }));
  const release = acquireInstanceLock(stateDir);
  assert.throws(() => acquireInstanceLock(stateDir), /another standin daemon is already running/);
  release();
  acquireInstanceLock(stateDir)();
});
