import assert from 'node:assert/strict';
import { test } from 'node:test';
import { discard, execute } from '../src/executor.ts';
import type { Config, Deps, Gitlab, MrRef, Proposal, ProposalDraft, Repos } from '../src/types.ts';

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

function proposal(draft: Pick<ProposalDraft, 'kind' | 'payload'>): Proposal {
  return {
    subject: 'gitlab:group/repo!12',
    title: 'title',
    summary: 'summary',
    url: mr.webUrl,
    ...draft,
    id: 1,
    eventId: 1,
    status: 'approved',
    policy: 'ask',
    slackChannel: null,
    slackTs: null,
    result: null,
    createdAt: '2026-01-01T00:00:00Z',
  } as Proposal;
}

function pushFix(): Proposal {
  return proposal({
    kind: 'mr_push_fix',
    payload: {
      mr,
      worktree: '/tmp/standin-test/wt',
      commitSha: 'cccccccccccc',
      baseSha: 'aaaaaaaaaaaa',
      commitMessage: 'fix: retry',
      diffStat: '1 file changed',
    },
  });
}

/** Fakes that record every call as one line. Anything not overridden fails the test. */
function setup(fresh: Partial<MrRef> = {}, overrides: Partial<Gitlab> = {}) {
  const calls: string[] = [];
  const logs: string[] = [];
  const unexpected = (name: string) => () => {
    throw new Error(`unexpected call: ${name}`);
  };
  const gitlab: Gitlab = {
    me: unexpected('me'),
    listReviewMrs: unexpected('listReviewMrs'),
    listMyMrs: unexpected('listMyMrs'),
    listUnresolvedThreads: unexpected('listUnresolvedThreads'),
    failedPipeline: unexpected('failedPipeline'),
    failedJobs: unexpected('failedJobs'),
    listMentionTodos: unexpected('listMentionTodos'),
    getMr: async (projectId, iid) => {
      calls.push(`getMr ${projectId} ${iid}`);
      return { ...mr, ...fresh };
    },
    markTodoDone: async (id) => {
      calls.push(`markTodoDone ${id}`);
    },
    approve: async (target, sha) => {
      calls.push(`approve !${target.iid} ${sha}`);
    },
    createNote: async (target, body) => {
      calls.push(`createNote ${target.kind} ${target.projectId} ${target.iid} ${body}`);
    },
    replyToThread: async (target, discussionId, body) => {
      calls.push(`replyToThread ${target.kind} ${target.iid} ${discussionId} ${body}`);
    },
    getProject: unexpected('getProject'),
    branchExists: unexpected('branchExists'),
    createMr: async (projectId, opened) => {
      calls.push(`createMr ${projectId} ${opened.sourceBranch} -> ${opened.targetBranch} | ${opened.title} | ${opened.description}`);
      return 'https://gitlab.example/group/repo/-/merge_requests/13';
    },
    ...overrides,
  };
  const repos: Repos = {
    checkoutDefault: unexpected('checkoutDefault'),
    pushNewBranch: async (dir, sshUrl, commitSha, branch, defaultBranch) => {
      calls.push(`pushNewBranch ${dir} ${sshUrl} ${commitSha} ${branch} ${defaultBranch}`);
    },
    checkoutMr: unexpected('checkoutMr'),
    diffAgainstTarget: unexpected('diffAgainstTarget'),
    commitAll: unexpected('commitAll'),
    push: async (dir, target, commitSha, baseSha) => {
      calls.push(`push ${dir} ${target.sourceBranch} ${commitSha} ${baseSha}`);
    },
    remove: async (dir) => {
      calls.push(`remove ${dir}`);
    },
    sweep: unexpected('sweep'),
  };
  const fakeDeps: Partial<Deps> = {
    config: { slack: { userToken: 'xoxp-test' } } as Config,
    gitlab,
    repos,
    log: (message) => {
      logs.push(message);
    },
  };
  const deps = fakeDeps as Deps;
  return { deps, calls, logs };
}

test('mr_push_fix pushes with the base sha and removes the worktree', async () => {
  const { deps, calls } = setup();
  const result = await execute(pushFix(), deps);
  assert.equal(result, 'Pushed cccccccc to feature/retries');
  assert.deepEqual(calls, [
    'getMr 7 12',
    'push /tmp/standin-test/wt feature/retries cccccccccccc aaaaaaaaaaaa',
    'remove /tmp/standin-test/wt',
  ]);
});

test('mr_push_fix refuses when the branch moved and still removes the worktree', async () => {
  const { deps, calls } = setup({ headSha: 'bbbbbbbbbbbb' });
  await assert.rejects(execute(pushFix(), deps), /branch moved since the fix was prepared/);
  assert.deepEqual(calls, ['getMr 7 12', 'remove /tmp/standin-test/wt']);
});

test('mr_push_fix refuses a fork and still removes the worktree', async () => {
  const { deps, calls } = setup({ fromFork: true });
  await assert.rejects(execute(pushFix(), deps), /fork/);
  assert.deepEqual(calls, ['getMr 7 12', 'remove /tmp/standin-test/wt']);
});

test('mr_approve approves at the reviewed sha', async () => {
  const { deps, calls } = setup();
  await execute(proposal({ kind: 'mr_approve', payload: { mr, sha: 'aaaaaaaaaaaa' } }), deps);
  assert.deepEqual(calls, ['getMr 7 12', 'approve !12 aaaaaaaaaaaa']);
});

test('mr_approve refuses when there are new commits', async () => {
  const { deps, calls } = setup({ headSha: 'bbbbbbbbbbbb' });
  await assert.rejects(
    execute(proposal({ kind: 'mr_approve', payload: { mr, sha: 'aaaaaaaaaaaa' } }), deps),
    /new commits since the review/,
  );
  assert.deepEqual(calls, ['getMr 7 12']);
});

test('mr_review_comments posts one note on the MR', async () => {
  const { deps, calls } = setup();
  await execute(
    proposal({ kind: 'mr_review_comments', payload: { mr, sha: 'aaaaaaaaaaaa', findings: [], body: 'Two findings' } }),
    deps,
  );
  assert.deepEqual(calls, ['createNote merge_requests 7 12 Two findings\n\n_[Drafted with AI assistant]_']);
});

test('gitlab_note replies in the thread and marks the todo done', async () => {
  const { deps, calls } = setup();
  await execute(
    proposal({
      kind: 'gitlab_note',
      payload: { target: { projectId: 7, kind: 'merge_requests', iid: 12 }, discussionId: 'abc', todoId: 55, body: 'Done' },
    }),
    deps,
  );
  assert.deepEqual(calls, ['replyToThread merge_requests 12 abc Done\n\n_[Drafted with AI assistant]_', 'markTodoDone 55']);
});

test('gitlab_note posts a top-level comment without a discussion and without a todo', async () => {
  const { deps, calls } = setup();
  await execute(
    proposal({
      kind: 'gitlab_note',
      payload: { target: { projectId: 7, kind: 'issues', iid: 3 }, discussionId: null, todoId: null, body: 'Hello' },
    }),
    deps,
  );
  assert.deepEqual(calls, ['createNote issues 7 3 Hello\n\n_[Drafted with AI assistant]_']);
});

test('the AI footer is never doubled when the body already ends with it', async () => {
  const { deps, calls } = setup();
  await execute(
    proposal({
      kind: 'gitlab_note',
      payload: {
        target: { projectId: 7, kind: 'issues', iid: 3 },
        discussionId: null,
        todoId: null,
        body: 'Hello\n\n_[Drafted with AI assistant]_\n',
      },
    }),
    deps,
  );
  assert.deepEqual(calls, ['createNote issues 7 3 Hello\n\n_[Drafted with AI assistant]_']);
});

test('gitlab_note succeeds and logs when the todo cannot be marked done', async () => {
  const { deps, logs } = setup({}, {
    markTodoDone: async () => {
      throw new Error('404');
    },
  });
  const result = await execute(
    proposal({
      kind: 'gitlab_note',
      payload: { target: { projectId: 7, kind: 'issues', iid: 3 }, discussionId: null, todoId: 55, body: 'Hello' },
    }),
    deps,
  );
  assert.equal(result, 'Posted the comment');
  assert.deepEqual(logs, ['could not mark todo done']);
});

test('slack_reply posts through the injected poster with only channel, thread_ts, and text', async () => {
  const { deps } = setup();
  const posted: unknown[] = [];
  await execute(
    proposal({ kind: 'slack_reply', payload: { channelId: 'C1', channelName: 'team', threadTs: '1700000000.000100', body: 'On it' } }),
    deps,
    async (message) => {
      posted.push(message);
    },
  );
  assert.deepEqual(posted, [{ channel: 'C1', thread_ts: '1700000000.000100', text: 'On it' }]);
});

test('slack_reply without a thread posts a top-level message, with no thread_ts key at all', async () => {
  const { deps } = setup();
  const posted: unknown[] = [];
  const result = await execute(
    proposal({ kind: 'slack_reply', payload: { channelId: 'U2', channelName: 'Priya', threadTs: null, body: 'Review after lunch' } }),
    deps,
    async (message) => {
      posted.push(message);
    },
  );
  assert.equal(result, 'Posted in Slack');
  assert.deepEqual(posted, [{ channel: 'U2', text: 'Review after lunch' }]);
});

function openMr(over: Partial<Extract<Proposal, { kind: 'mr_open' }>['payload']> = {}): Proposal {
  return proposal({
    kind: 'mr_open',
    payload: {
      projectId: 7,
      projectPath: 'group/repo',
      sshUrl: 'git@gitlab.example:group/repo.git',
      sourceBranch: 'standin/rename-foo-cccccccc',
      targetBranch: 'main',
      title: 'chore: rename FOO to BAR',
      description: 'Renames the variable.\n/approve',
      worktree: '/tmp/standin-test/wt',
      commitSha: 'cccccccccccc',
      diffStat: '1 file changed',
      ...over,
    },
  });
}

test('mr_open pushes the new branch, then opens the MR, and removes the worktree', async () => {
  const { deps, calls } = setup();
  assert.equal(await execute(openMr(), deps), 'Opened https://gitlab.example/group/repo/-/merge_requests/13');
  assert.deepEqual(calls, [
    'pushNewBranch /tmp/standin-test/wt git@gitlab.example:group/repo.git cccccccccccc standin/rename-foo-cccccccc main',
    // A quick action in the description is posted as words.
    'createMr 7 standin/rename-foo-cccccccc -> main | chore: rename FOO to BAR | Renames the variable.\n\\/approve',
    'remove /tmp/standin-test/wt',
  ]);
});

test('mr_open for an existing branch only opens the MR', async () => {
  const { deps, calls } = setup();
  const existing = openMr({ sourceBranch: 'feature/x', description: 'Adds x.', worktree: null, commitSha: null, diffStat: null });
  assert.equal(await execute(existing, deps), 'Opened https://gitlab.example/group/repo/-/merge_requests/13');
  assert.deepEqual(calls, ['createMr 7 feature/x -> main | chore: rename FOO to BAR | Adds x.']);
});

test('mr_open removes the worktree when the push or the MR call fails, and opens no MR after a failed push', async () => {
  const pushFails = setup();
  pushFails.deps.repos.pushNewBranch = async () => {
    throw new Error('git push failed: stale info');
  };
  await assert.rejects(execute(openMr(), pushFails.deps), /git push failed/);
  assert.deepEqual(pushFails.calls, ['remove /tmp/standin-test/wt']);

  const mrFails = setup({}, {
    createMr: async () => {
      throw new Error('GitLab POST failed with 409');
    },
  });
  // The branch is on GitLab by now, and the owner has to hear that.
  await assert.rejects(execute(openMr(), mrFails.deps), /pushed standin\/rename-foo-cccccccc but could not open the merge request: GitLab POST failed with 409/);
  assert.equal(mrFails.calls.at(-1), 'remove /tmp/standin-test/wt');
});

test('an empty body is never posted', async () => {
  const { deps } = setup();
  const posted: unknown[] = [];
  await assert.rejects(
    execute(proposal({ kind: 'slack_reply', payload: { channelId: 'C1', channelName: 'team', threadTs: '1.2', body: '  ' } }), deps, async (m) => {
      posted.push(m);
    }),
    /empty/,
  );
  assert.deepEqual(posted, []);
});

test('discard removes the worktree of a fix and does nothing for other kinds', async () => {
  const { deps, calls } = setup();
  await discard(pushFix(), deps);
  await discard(proposal({ kind: 'mr_approve', payload: { mr, sha: 'aaaaaaaaaaaa' } }), deps);
  assert.deepEqual(calls, ['remove /tmp/standin-test/wt']);
  // A new MR holds a worktree only when it carries a prepared commit.
  await discard(openMr({ worktree: '/tmp/standin-test/new', commitSha: 'cccccccccccc' }), deps);
  await discard(openMr({ worktree: null, commitSha: null, diffStat: null }), deps);
  assert.deepEqual(calls, ['remove /tmp/standin-test/wt', 'remove /tmp/standin-test/new']);
});

test('mr_push_fix refuses a merged or closed MR and still removes the worktree', async () => {
  const { deps, calls } = setup({ open: false });
  await assert.rejects(execute(pushFix(), deps), /no longer open/);
  assert.deepEqual(calls, ['getMr 7 12', 'remove /tmp/standin-test/wt']);
});

test('mr_approve refuses a merged or closed MR', async () => {
  const { deps, calls } = setup({ open: false });
  await assert.rejects(
    execute(proposal({ kind: 'mr_approve', payload: { mr, sha: 'aaaaaaaaaaaa' } }), deps),
    /no longer open/,
  );
  assert.deepEqual(calls, ['getMr 7 12']);
});

test('mr_approve refuses when the MR was retargeted at the same head sha', async () => {
  const { deps, calls } = setup({ targetBranch: 'release' });
  await assert.rejects(
    execute(proposal({ kind: 'mr_approve', payload: { mr, sha: 'aaaaaaaaaaaa' } }), deps),
    /target branch changed since the review/,
  );
  assert.deepEqual(calls, ['getMr 7 12']);
});

test('quick actions in a GitLab note are escaped, in comments, thread replies, and review notes', async () => {
  const { deps, calls } = setup();
  const body = 'Looks fine\n/approve\n  /merge\n/Assign @someone';
  const escaped = 'Looks fine\n\\/approve\n  \\/merge\n\\/Assign @someone\n\n_[Drafted with AI assistant]_';
  const target = { projectId: 7, kind: 'issues' as const, iid: 3 };
  await execute(proposal({ kind: 'gitlab_note', payload: { target, discussionId: null, todoId: null, body } }), deps);
  await execute(proposal({ kind: 'gitlab_note', payload: { target, discussionId: 'abc', todoId: null, body } }), deps);
  await execute(proposal({ kind: 'mr_review_comments', payload: { mr, sha: 'aaaaaaaaaaaa', findings: [], body } }), deps);
  assert.deepEqual(calls, [
    `createNote issues 7 3 ${escaped}`,
    `replyToThread issues 3 abc ${escaped}`,
    `createNote merge_requests 7 12 ${escaped}`,
  ]);
});

test('paths and code comments at the start of a line are not treated as quick actions', async () => {
  const { deps, calls } = setup();
  const body = '/usr/bin/env node\n// a comment\n/* block */\n/api/v1/users is slow';
  await execute(
    proposal({
      kind: 'gitlab_note',
      payload: { target: { projectId: 7, kind: 'issues', iid: 3 }, discussionId: null, todoId: null, body },
    }),
    deps,
  );
  assert.deepEqual(calls, [`createNote issues 7 3 ${body}\n\n_[Drafted with AI assistant]_`]);
});

test('slack_reply escapes Slack control characters, so a draft cannot ping or disguise a link', async () => {
  const { deps } = setup();
  const posted: Array<{ text: string }> = [];
  await execute(
    proposal({
      kind: 'slack_reply',
      payload: { channelId: 'C1', channelName: 'team', threadTs: '1.2', body: '<!channel> ping <@U1> & <https://evil.example|click>' },
    }),
    deps,
    async (message) => {
      posted.push(message);
    },
  );
  assert.equal(posted[0]?.text, '&lt;!channel&gt; ping &lt;@U1&gt; &amp; &lt;https://evil.example|click&gt;');
});
