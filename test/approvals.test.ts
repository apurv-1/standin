import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  APPROVE_ACTION,
  EDIT_ACTION,
  EDIT_BLOCK,
  EDIT_CALLBACK,
  EDIT_INPUT,
  REJECT_ACTION,
  SLACK_TEXT_LIMIT,
  approvalMessage,
  editModal,
  escapeMrkdwn,
  outcomeMessage,
} from '../src/approvals/blocks.ts';
import type { Block, Button, ModalView } from '../src/approvals/blocks.ts';
import { createApprovals, parseProposalId } from '../src/approvals/slack.ts';
import type { Decision, MrRef, Proposal, ProposalDraft, Store } from '../src/types.ts';

const OWNER = 'U_OWNER';
const DM = 'D_OWNER';

const mr: MrRef = {
  projectId: 7,
  projectPath: 'group/repo',
  iid: 12,
  title: 'Add retries',
  webUrl: 'https://gitlab.example.com/group/repo/-/merge_requests/12',
  sourceBranch: 'retries',
  targetBranch: 'main',
  headSha: 'abc123',
  author: 'owner',
  sshUrl: 'git@gitlab.example.com:group/repo.git',
  fromFork: false,
  open: true,
};

const base = {
  subject: 'gitlab:group/repo!12',
  title: 'Something on !12',
  summary: 'Did a thing.',
  url: mr.webUrl,
};

const drafts = {
  mr_push_fix: {
    ...base,
    kind: 'mr_push_fix',
    payload: {
      mr,
      worktree: '/nowhere',
      commitSha: 'def456',
      baseSha: 'abc123',
      commitMessage: 'fix: handle empty input',
      diffStat: ' src/a.ts | 4 ++--',
    },
  },
  mr_approve: { ...base, kind: 'mr_approve', payload: { mr, sha: 'abc123' } },
  mr_review_comments: {
    ...base,
    kind: 'mr_review_comments',
    payload: { mr, sha: 'abc123', findings: [], body: 'Review body' },
  },
  gitlab_note: {
    ...base,
    kind: 'gitlab_note',
    payload: { target: { projectId: 7, kind: 'merge_requests', iid: 12 }, discussionId: null, todoId: null, body: 'Note body' },
  },
  slack_reply: { ...base, kind: 'slack_reply', payload: { channelId: 'C1', channelName: 'team', threadTs: '1.2', body: 'Reply body' } },
  mr_open: {
    ...base,
    kind: 'mr_open',
    payload: {
      projectId: 7,
      projectPath: 'group/repo',
      sshUrl: 'git@gitlab.example.com:group/repo.git',
      sourceBranch: 'standin/rename-foo-def45678',
      targetBranch: 'main',
      title: 'chore: rename FOO to BAR',
      description: 'Renames the variable.',
      worktree: '/nowhere',
      commitSha: 'def45678',
      diffStat: ' src/env.ts | 2 +-',
    },
  },
} satisfies { [K in ProposalDraft['kind']]: Extract<ProposalDraft, { kind: K }> };

function proposal(draft: ProposalDraft, over: Partial<Pick<Proposal, 'id' | 'status' | 'policy' | 'slackChannel' | 'slackTs' | 'result'>> = {}): Proposal {
  return {
    ...draft,
    id: 42,
    eventId: 1,
    status: 'pending',
    policy: 'ask',
    slackChannel: null,
    slackTs: null,
    result: null,
    createdAt: '2026-01-01T00:00:00Z',
    ...over,
  };
}

function buttons(blocks: Block[]): Button[] {
  return blocks.flatMap((b) => (b.type === 'actions' ? b.elements : []));
}

function sectionTexts(blocks: Block[]): string[] {
  return blocks.flatMap((b) => (b.type === 'section' ? [b.text.text] : []));
}

function allText(blocks: Block[]): string {
  return JSON.stringify(blocks);
}

test('approval message has header, summary, context link, and buttons carrying the id', () => {
  const { text, blocks } = approvalMessage(proposal(drafts.mr_approve));
  assert.deepEqual(blocks[0], { type: 'header', text: { type: 'plain_text', text: 'Something on !12' } });
  assert.equal(sectionTexts(blocks)[0], 'Did a thing.');
  const context = blocks.find((b) => b.type === 'context');
  assert.ok(context && context.type === 'context');
  assert.match(context.elements[0]!.text, /Approve merge request/);
  assert.match(context.elements[0]!.text, /<https:\/\/gitlab\.example\.com\/group\/repo\/-\/merge_requests\/12\|Open context>/);
  assert.match(text, /Something on !12/);

  const [approve, reject, ...rest] = buttons(blocks);
  assert.equal(approve?.action_id, APPROVE_ACTION);
  assert.equal(approve?.style, 'primary');
  assert.equal(approve?.value, '42');
  assert.equal(reject?.action_id, REJECT_ACTION);
  assert.equal(reject?.style, 'danger');
  assert.equal(reject?.value, '42');
  assert.equal(rest.length, 0);
});

test('Edit is offered only for kinds with a body', () => {
  for (const draft of Object.values(drafts)) {
    const ids = buttons(approvalMessage(proposal(draft)).blocks).map((b) => b.action_id);
    const expectEdit = 'body' in draft.payload;
    assert.deepEqual(ids, expectEdit ? [APPROVE_ACTION, REJECT_ACTION, EDIT_ACTION] : [APPROVE_ACTION, REJECT_ACTION], draft.kind);
    for (const b of buttons(approvalMessage(proposal(draft)).blocks)) assert.equal(b.value, '42');
  }
});

test('preview depends on the kind', () => {
  const fix = sectionTexts(approvalMessage(proposal(drafts.mr_push_fix)).blocks).at(-1)!;
  assert.equal(fix, '```\nfix: handle empty input\n\nsrc/a.ts | 4 ++--\n```');

  const approve = sectionTexts(approvalMessage(proposal(drafts.mr_approve)).blocks).at(-1)!;
  assert.match(approve, /`abc123`/);

  for (const [draft, body] of [
    [drafts.mr_review_comments, 'Review body'],
    [drafts.gitlab_note, 'Note body'],
    [drafts.slack_reply, 'Reply body'],
  ] as const) {
    assert.equal(sectionTexts(approvalMessage(proposal(draft)).blocks).at(-1), '```\n' + body + '\n```');
  }
});

test('a Slack post shows its destination and whether it is a thread reply or a new message', () => {
  const reply = sectionTexts(approvalMessage(proposal(drafts.slack_reply)).blocks);
  assert.equal(reply.at(-2), 'Thread reply in `team` (`C1`)');

  const fresh = { ...drafts.slack_reply.payload, threadTs: null };
  const named = sectionTexts(approvalMessage(proposal({ ...drafts.slack_reply, payload: { ...fresh, channelName: '#back`end <!channel>' } })).blocks);
  // The name came from a model: it cannot close the code span or ping anyone.
  assert.equal(named.at(-2), 'New message to `#backend &lt;!channel&gt;` (`C1`)');
  const unnamed = sectionTexts(approvalMessage(proposal({ ...drafts.slack_reply, payload: { ...fresh, channelName: null } })).blocks);
  assert.equal(unnamed.at(-2), 'New message to `C1`');
});

test('mr_open preview shows project, branches, title, description, and the diff stat', () => {
  const message = approvalMessage(proposal(drafts.mr_open));
  const sections = sectionTexts(message.blocks);
  assert.deepEqual(sections.slice(-3), [
    'Opens a merge request in `group/repo`\n`standin/rename-foo-def45678` -&gt; `main`\nPushes the commit below as a new branch first.',
    '```\nchore: rename FOO to BAR\n\nRenames the variable.\n```',
    '```\nsrc/env.ts | 2 +-\n```',
  ]);
  const context = message.blocks.find((b) => b.type === 'context');
  assert.ok(context && context.type === 'context');
  assert.match(context.elements[0]!.text, /^Open merge request/);

  const existing = { ...drafts.mr_open.payload, sourceBranch: 'feature/x', worktree: null, commitSha: null, diffStat: null };
  assert.deepEqual(sectionTexts(approvalMessage(proposal({ ...drafts.mr_open, payload: existing })).blocks).slice(-2), [
    'Opens a merge request in `group/repo`\n`feature/x` -&gt; `main`\nThe source branch already exists. Nothing is pushed.',
    '```\nchore: rename FOO to BAR\n\nRenames the variable.\n```',
  ]);

  // Model text in the title, the description, or the branch cannot ping, link, or leave its code block.
  const evil = { ...existing, sourceBranch: 'x`<!here>', title: 'feat: <!channel>', description: '```\n<@U1> <https://evil.example|click>' };
  const text = allText(approvalMessage(proposal({ ...drafts.mr_open, payload: evil })).blocks);
  assert.ok(!/<[!@]|<https:\/\/evil/.test(text));
  assert.ok(!text.includes('```\\n<'));

  // A description too long to show in full cannot be approved from the DM.
  const long = { ...existing, description: '<'.repeat(9000) };
  const ids = buttons(approvalMessage(proposal({ ...drafts.mr_open, payload: long })).blocks).map((b) => b.action_id);
  assert.deepEqual(ids, [REJECT_ACTION]);
});

function withBody(body: string): Proposal {
  return proposal({ ...drafts.slack_reply, payload: { ...drafts.slack_reply.payload, body } });
}

function unescape(text: string): string {
  return text.replaceAll('&lt;', '<').replaceAll('&gt;', '>').replaceAll('&amp;', '&');
}

test('a long body is shown in full across several sections, and can be approved', () => {
  // The longest reply a handler allows, with every character escaped to four, plus a pair that must not be split.
  const body = `${'<'.repeat(2000)}\u{1F600}&${'>'.repeat(1997)}`;
  const blocks = approvalMessage(withBody(body)).blocks;
  const sections = sectionTexts(blocks);
  for (const text of sections) assert.ok(text.length <= SLACK_TEXT_LIMIT, `section is ${text.length} long`);
  assert.ok(blocks.length <= 50);

  const code = sections.filter((text) => text.startsWith('```'));
  assert.ok(code.length > 1);
  const shown = code.map((text) => {
    const inner = /^```\n([^]*)\n```$/.exec(text)?.[1];
    assert.ok(inner !== undefined, 'every code section is one closed code block');
    // Cutting must not leave half an entity behind.
    assert.doesNotMatch(inner, /&(?!amp;|lt;|gt;)|[<>]/);
    return unescape(inner);
  });
  assert.equal(shown.join(''), body);
  assert.doesNotMatch(allText(blocks), /Truncated|too long/);
  assert.deepEqual(buttons(blocks).map((b) => b.action_id), [APPROVE_ACTION, REJECT_ACTION, EDIT_ACTION]);

  const short = approvalMessage(proposal(drafts.gitlab_note)).blocks;
  assert.doesNotMatch(allText(short), /Truncated|too long/);
});

test('a body too long to show in full can only be rejected', () => {
  const blocks = approvalMessage(withBody('<'.repeat(40000))).blocks;
  const sections = sectionTexts(blocks);
  for (const text of sections) assert.ok(text.length <= SLACK_TEXT_LIMIT, `section is ${text.length} long`);
  assert.match(sections.at(-2)!, /Truncated\. The full text is 40000 characters long\./);
  assert.doesNotMatch(sections.at(-2)!.replaceAll('&lt;', ''), /[&<]/);
  assert.match(sections.at(-1)!, /cannot be approved from Slack/);
  assert.deepEqual(buttons(blocks).map((b) => b.action_id), [REJECT_ACTION]);
});

test('a long result in an outcome message is truncated, with a note', () => {
  const done = outcomeMessage(proposal(drafts.gitlab_note, { status: 'failed', result: '<'.repeat(5000) }));
  const texts = sectionTexts(done.blocks);
  assert.equal(texts.length, 2);
  assert.ok(texts[1]!.length <= SLACK_TEXT_LIMIT);
  assert.match(texts[1]!, /Truncated\. The full text is 5000 characters long\./);
});

test('a long summary and title are cut to Slack limits', () => {
  const draft: ProposalDraft = { ...drafts.mr_approve, title: 't'.repeat(400), summary: 's'.repeat(9000) };
  const blocks = approvalMessage(proposal(draft)).blocks;
  const header = blocks[0];
  assert.ok(header?.type === 'header' && header.text.text.length <= 150);
  for (const text of sectionTexts(blocks)) assert.ok(text.length <= SLACK_TEXT_LIMIT);
});

test('untrusted text cannot inject mentions, links, or break out of the code block', () => {
  assert.equal(escapeMrkdwn('<!channel> & <@U1>'), '&lt;!channel&gt; &amp; &lt;@U1&gt;');

  const evil = '<!channel> & <https://evil.example|click> ``` <!here>';
  const draft: ProposalDraft = {
    ...drafts.slack_reply,
    title: evil,
    summary: evil,
    url: 'https://gitlab.example.com/a|b>c?x=1&y=<!channel>',
    payload: { ...drafts.slack_reply.payload, body: evil },
  };
  const pending = proposal(draft);
  const done = proposal(draft, { status: 'failed', result: evil });
  for (const message of [approvalMessage(pending), outcomeMessage(done)]) {
    for (const block of message.blocks) {
      // Header text is plain_text, which Slack never parses.
      if (block.type === 'header') continue;
      const texts = block.type === 'section' ? [block.text] : block.type === 'context' ? block.elements : [];
      for (const t of texts) {
        assert.equal(t.verbatim, true);
        assert.doesNotMatch(t.text, /<!|<@|<https:\/\/evil/);
        assert.doesNotMatch(t.text, /&(?!amp;|lt;|gt;)/);
      }
    }
    assert.doesNotMatch(message.text, /<!|<https/);
  }
  const preview = sectionTexts(approvalMessage(pending).blocks).at(-1)!;
  assert.equal(preview.match(/```/g)?.length, 2);

  const context = approvalMessage(pending).blocks.find((b) => b.type === 'context');
  assert.ok(context?.type === 'context');
  const link = context.elements[0]!.text.match(/<[^>]*>/g);
  assert.equal(link?.length, 1);
  assert.match(link[0]!, /^<https:\/\/gitlab\.example\.com\/[^|]*\|Open context>$/);
});

test('a url that is not http(s) gets no link', () => {
  const draft: ProposalDraft = { ...drafts.mr_approve, url: 'javascript:alert(1)' };
  assert.doesNotMatch(allText(approvalMessage(proposal(draft)).blocks), /javascript|Open context/);
});

test('outcome message for executed, failed, and rejected', () => {
  const executed = outcomeMessage(proposal(drafts.mr_push_fix, { status: 'executed', result: 'Pushed def456', policy: 'auto' }));
  assert.equal(executed.text, 'Done: Something on !12');
  assert.equal(sectionTexts(executed.blocks)[0], '*Done:* Something on !12');
  assert.equal(sectionTexts(executed.blocks)[1], '```\nPushed def456\n```');
  assert.match(allText(executed.blocks), /Automatic/);

  const failed = outcomeMessage(proposal(drafts.mr_approve, { status: 'failed', result: 'GitLab said 409' }));
  assert.equal(failed.text, 'Failed: Something on !12');
  assert.match(sectionTexts(failed.blocks)[1]!, /GitLab said 409/);
  assert.doesNotMatch(allText(failed.blocks), /Automatic/);

  const rejected = outcomeMessage(proposal(drafts.slack_reply, { status: 'rejected' }));
  assert.equal(rejected.text, 'Rejected: Something on !12');
  assert.equal(sectionTexts(rejected.blocks).length, 1);

  for (const message of [executed, failed, rejected]) assert.equal(buttons(message.blocks).length, 0);
});

test('edit modal is prefilled and carries the id', () => {
  const view = editModal(42, 'Reply body');
  assert.equal(view.callback_id, EDIT_CALLBACK);
  assert.equal(view.private_metadata, '42');
  assert.ok(view.title.text.length <= 24);
  assert.deepEqual(view.blocks[0]?.element, {
    type: 'plain_text_input',
    action_id: EDIT_INPUT,
    multiline: true,
    initial_value: 'Reply body',
  });
  assert.equal(view.blocks[0]?.block_id, EDIT_BLOCK);
});

test('parseProposalId accepts only positive integers', () => {
  assert.equal(parseProposalId('42'), 42);
  for (const bad of ['0', '-1', '4.2', '42abc', ' 42', '', '1e3', '99999999999999999999', 42, null, undefined]) {
    assert.equal(parseProposalId(bad), null, String(bad));
  }
});

interface Harness {
  approvals: ReturnType<typeof createApprovals>;
  posts: { channel: string; text: string; blocks?: Block[] }[];
  updates: { channel: string; ts: string; text: string; blocks: Block[] }[];
  views: { triggerId: string; view: ModalView }[];
  decisions: { id: number; decision: Decision; editedBody: string | undefined }[];
  commands: string[];
  instructions: { text: string; ts: string; channel: string }[];
  logs: string[];
  acks: (Record<string, unknown> | undefined)[];
  slackMessages: { id: number; channel: string; ts: string }[];
  ack: (response?: Record<string, unknown>) => Promise<void>;
}

interface HarnessOptions {
  proposals?: Proposal[];
  failUpdate?: boolean;
  failDecision?: boolean;
  /** Stands in for the daemon: runs inside the hook and returns whether the decision was applied. Default: applied. */
  decide?: (h: Pick<Harness, 'updates'>) => boolean;
}

function harness(options: HarnessOptions = {}): Harness {
  const h: Omit<Harness, 'approvals' | 'ack'> = {
    posts: [],
    updates: [],
    views: [],
    decisions: [],
    commands: [],
    instructions: [],
    logs: [],
    acks: [],
    slackMessages: [],
  };
  // Only the methods the approval flow uses are real. Anything else is a bug worth failing on.
  const store = new Proxy(
    {
      getProposal: (id: number) => options.proposals?.find((p) => p.id === id) ?? null,
      setProposalSlackMessage: (id: number, channel: string, ts: string) => {
        h.slackMessages.push({ id, channel, ts });
      },
    } as Partial<Store>,
    {
      get(target, prop) {
        if (prop in target) return target[prop as keyof Store];
        throw new Error(`unexpected store call: ${String(prop)}`);
      },
    },
  ) as Store;

  const approvals = createApprovals({
    client: {
      async postMessage(channel, text, blocks) {
        h.posts.push(blocks ? { channel, text, blocks } : { channel, text });
        return `ts-${h.posts.length}`;
      },
      async updateMessage(channel, ts, text, blocks) {
        if (options.failUpdate) throw new Error('message_not_found');
        h.updates.push({ channel, ts, text, blocks });
      },
      async openView(triggerId, view) {
        h.views.push({ triggerId, view });
      },
    },
    store,
    hooks: {
      async onDecision(id, decision, editedBody) {
        if (options.failDecision) throw new Error('boom <!channel>');
        h.decisions.push({ id, decision, editedBody });
        return options.decide ? options.decide(h) : true;
      },
      async onCommand(command) {
        h.commands.push(command);
        return `ran ${command}`;
      },
      async onInstruction(text, ts, channel) {
        if (text === 'explode') throw new Error('store is closed');
        h.instructions.push({ text, ts, channel });
        return 'On it.';
      },
    },
    ownerUserId: OWNER,
    dmChannel: DM,
    log: (message) => {
      h.logs.push(message);
    },
  });
  return {
    ...h,
    approvals,
    ack: async (response) => {
      h.acks.push(response);
    },
  };
}

function click(actionId: string, value: unknown, user = OWNER): unknown {
  return { type: 'block_actions', user: { id: user }, trigger_id: 'trig-1', actions: [{ action_id: actionId, value }] };
}

function submission(text: unknown, metadata = '42', user = OWNER): unknown {
  return {
    type: 'view_submission',
    user: { id: user },
    view: {
      callback_id: EDIT_CALLBACK,
      private_metadata: metadata,
      state: { values: { [EDIT_BLOCK]: { [EDIT_INPUT]: { type: 'plain_text_input', value: text } } } },
    },
  };
}

test('requestApproval posts to the owner DM and saves the message', async () => {
  const h = harness();
  await h.approvals.requestApproval(proposal(drafts.gitlab_note));
  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0]?.channel, DM);
  assert.equal(buttons(h.posts[0]?.blocks ?? []).length, 3);
  assert.deepEqual(h.slackMessages, [{ id: 42, channel: DM, ts: 'ts-1' }]);
});

test('reportOutcome updates the approval DM when there is one, otherwise posts', async () => {
  const withDm = harness();
  await withDm.approvals.reportOutcome(proposal(drafts.gitlab_note, { status: 'executed', result: 'Posted', slackChannel: DM, slackTs: '111.222' }));
  assert.equal(withDm.posts.length, 0);
  assert.equal(withDm.updates[0]?.ts, '111.222');
  assert.equal(buttons(withDm.updates[0]?.blocks ?? []).length, 0);

  const auto = harness();
  await auto.approvals.reportOutcome(proposal(drafts.mr_approve, { status: 'executed', result: 'Approved', policy: 'auto' }));
  assert.equal(auto.updates.length, 0);
  assert.equal(auto.posts[0]?.channel, DM);
  assert.equal(auto.posts[0]?.text, 'Done: Something on !12');

  const gone = harness({ failUpdate: true });
  await gone.approvals.reportOutcome(proposal(drafts.gitlab_note, { status: 'failed', result: 'nope', slackChannel: DM, slackTs: '111.222' }));
  assert.equal(gone.posts.length, 1);
});

test('approve and reject clicks from the owner call the hook, after the ack', async () => {
  const h = harness();
  await h.approvals.handleInteractive(click(APPROVE_ACTION, '42'), async (response) => {
    assert.equal(h.decisions.length, 0, 'ack must come before the decision');
    h.acks.push(response);
  });
  await h.approvals.handleInteractive(click(REJECT_ACTION, '43'), h.ack);
  assert.deepEqual(h.decisions, [
    { id: 42, decision: 'approve', editedBody: undefined },
    { id: 43, decision: 'reject', editedBody: undefined },
  ]);
  assert.deepEqual(h.acks, [undefined, undefined]);
});

test('clicks from anyone but the owner are acked, logged, and ignored', async () => {
  const h = harness({ proposals: [proposal(drafts.gitlab_note)] });
  await h.approvals.handleInteractive(click(APPROVE_ACTION, '42', 'U_OTHER'), h.ack);
  await h.approvals.handleInteractive(click(EDIT_ACTION, '42', 'U_OTHER'), h.ack);
  await h.approvals.handleInteractive({ type: 'block_actions', actions: [{ action_id: APPROVE_ACTION, value: '42' }] }, h.ack);
  assert.equal(h.acks.length, 3);
  assert.equal(h.decisions.length, 0);
  assert.equal(h.views.length, 0);
  assert.equal(h.logs.length, 3);
});

test('invalid button values and unknown actions are ignored', async () => {
  const h = harness();
  for (const value of ['abc', '42; drop', '0', '-5', '', undefined, 42]) {
    await h.approvals.handleInteractive(click(APPROVE_ACTION, value), h.ack);
  }
  await h.approvals.handleInteractive(click('something_else', '42'), h.ack);
  await h.approvals.handleInteractive('garbage', h.ack);
  await h.approvals.handleInteractive({ type: 'block_actions', user: { id: OWNER }, actions: 'nope' }, h.ack);
  assert.equal(h.acks.length, 10);
  assert.equal(h.decisions.length, 0);
});

test('edit opens a modal prefilled with the current body', async () => {
  const h = harness({ proposals: [proposal(drafts.slack_reply)] });
  await h.approvals.handleInteractive(click(EDIT_ACTION, '42'), h.ack);
  assert.equal(h.views.length, 1);
  assert.equal(h.views[0]?.triggerId, 'trig-1');
  assert.equal(h.views[0]?.view.private_metadata, '42');
  assert.equal(h.views[0]?.view.blocks[0]?.element.initial_value, 'Reply body');
  assert.equal(h.decisions.length, 0);
});

test('edit is refused for settled, missing, bodiless, and oversized proposals', async () => {
  const long: ProposalDraft = { ...drafts.gitlab_note, payload: { ...drafts.gitlab_note.payload, body: 'x'.repeat(3001) } };
  const h = harness({
    proposals: [
      proposal(drafts.slack_reply, { id: 1, status: 'executed', result: 'Replied in Slack', slackChannel: DM, slackTs: '111.222' }),
      proposal(drafts.mr_approve, { id: 2 }),
      proposal(long, { id: 3 }),
    ],
  });
  await h.approvals.handleInteractive(click(EDIT_ACTION, '1'), h.ack);
  await h.approvals.handleInteractive(click(EDIT_ACTION, '99'), h.ack);
  await h.approvals.handleInteractive(click(EDIT_ACTION, '2'), h.ack);
  await h.approvals.handleInteractive(click(EDIT_ACTION, '3'), h.ack);
  assert.equal(h.views.length, 0);
  // The settled proposal gets its DM replaced by the real state, without buttons.
  assert.deepEqual(h.updates.map((u) => [u.ts, u.text, buttons(u.blocks).length]), [['111.222', 'Done: Something on !12', 0]]);
  assert.match(h.posts[0]?.text ?? '', /#99 is no longer waiting/);
  assert.match(h.posts[1]?.text ?? '', /#3 is 3001 characters long/);
  assert.equal(h.posts.length, 2);
});

test('an approve tap and an edit submission show "Working on it" without buttons before the hook runs', async () => {
  for (const tap of [click(APPROVE_ACTION, '42'), submission('Better reply')]) {
    const seenInHook: string[] = [];
    const h = harness({
      proposals: [proposal(drafts.gitlab_note, { slackChannel: DM, slackTs: '111.222' })],
      decide: ({ updates }) => {
        seenInHook.push(...updates.map((u) => u.text));
        return true;
      },
    });
    await h.approvals.handleInteractive(tap, h.ack);
    assert.deepEqual(seenInHook, ['Working on it: Something on !12']);
    assert.equal(h.updates.length, 1);
    assert.equal(h.updates[0]?.ts, '111.222');
    assert.equal(buttons(h.updates[0]?.blocks ?? []).length, 0);
    assert.equal(h.decisions.length, 1);
  }
});

test('a reject tap does not show "Working on it"', async () => {
  const h = harness({ proposals: [proposal(drafts.gitlab_note, { slackChannel: DM, slackTs: '111.222' })] });
  await h.approvals.handleInteractive(click(REJECT_ACTION, '42'), h.ack);
  assert.equal(h.updates.length, 0);
  assert.equal(h.decisions.length, 1);
});

test('a tap on a proposal that is no longer pending updates the DM to its current state', async () => {
  for (const actionId of [APPROVE_ACTION, REJECT_ACTION]) {
    const h = harness({
      proposals: [proposal(drafts.gitlab_note, { status: 'rejected', slackChannel: DM, slackTs: '111.222' })],
      decide: () => false,
    });
    await h.approvals.handleInteractive(click(actionId, '42'), h.ack);
    assert.deepEqual(h.updates.map((u) => [u.ts, u.text, buttons(u.blocks).length]), [['111.222', 'Rejected: Something on !12', 0]]);
    assert.equal(h.posts.length, 0);
  }
});

test('a decision that fails puts the buttons back instead of leaving "Working on it"', async () => {
  const h = harness({
    proposals: [proposal(drafts.gitlab_note, { slackChannel: DM, slackTs: '111.222' })],
    failDecision: true,
  });
  await h.approvals.handleInteractive(click(APPROVE_ACTION, '42'), h.ack);
  assert.deepEqual(h.updates.map((u) => buttons(u.blocks).length), [0, 3]);
  assert.match(h.posts[0]?.text ?? '', /Could not approve proposal #42/);
});

test('a DM that cannot be updated does not stop the decision', async () => {
  const h = harness({
    proposals: [proposal(drafts.gitlab_note, { slackChannel: DM, slackTs: '111.222' })],
    failUpdate: true,
  });
  await h.approvals.handleInteractive(click(APPROVE_ACTION, '42'), h.ack);
  assert.equal(h.decisions.length, 1);
  assert.equal(h.logs.length, 1);
});

test('an edit submission approves with the edited body', async () => {
  const h = harness();
  await h.approvals.handleInteractive(submission('  Better reply  '), h.ack);
  assert.deepEqual(h.acks, [undefined]);
  assert.deepEqual(h.decisions, [{ id: 42, decision: 'approve', editedBody: 'Better reply' }]);
});

test('an empty edit submission gets a view error and no decision', async () => {
  const h = harness();
  await h.approvals.handleInteractive(submission('   \n'), h.ack);
  await h.approvals.handleInteractive(submission(null), h.ack);
  assert.equal(h.decisions.length, 0);
  for (const ack of h.acks) {
    assert.deepEqual(ack, { response_action: 'errors', errors: { [EDIT_BLOCK]: 'The text cannot be empty.' } });
  }
  assert.equal(h.acks.length, 2);
});

test('edit submissions from other users, with bad ids, or from other modals are ignored', async () => {
  const h = harness();
  await h.approvals.handleInteractive(submission('text', '42', 'U_OTHER'), h.ack);
  await h.approvals.handleInteractive(submission('text', '42x'), h.ack);
  await h.approvals.handleInteractive({ type: 'view_submission', user: { id: OWNER }, view: { callback_id: 'other' } }, h.ack);
  assert.deepEqual(h.acks, [undefined, undefined, undefined]);
  assert.equal(h.decisions.length, 0);
});

test('a failing decision hook is caught and reported to the owner, escaped', async () => {
  const h = harness({ failDecision: true });
  await h.approvals.handleInteractive(click(APPROVE_ACTION, '42'), h.ack);
  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0]?.text, 'Could not approve proposal #42: boom &lt;!channel&gt;');
  assert.equal(h.logs.length, 1);
});

test('say posts text that cannot render as a link, a mention, or a broadcast', async () => {
  const h = harness();
  await h.approvals.say('<https://x|y> & <!channel>');
  assert.equal(h.posts[0]?.text, '&lt;https://x|y&gt; &amp; &lt;!channel&gt;');
});

test('requestApproval redraws the existing DM with its buttons instead of posting a new one', async () => {
  const h = harness();
  await h.approvals.requestApproval(proposal(drafts.slack_reply, { slackChannel: DM, slackTs: '111.222' }));
  assert.equal(h.posts.length, 0);
  assert.equal(h.slackMessages.length, 0);
  assert.equal(h.updates.length, 1);
  assert.equal(h.updates[0]?.channel, DM);
  assert.equal(h.updates[0]?.ts, '111.222');
  assert.deepEqual(buttons(h.updates[0]!.blocks).map((b) => b.action_id), [APPROVE_ACTION, REJECT_ACTION, EDIT_ACTION]);
});

test('a throwing ack or client never escapes the handlers', async () => {
  const h = harness();
  const badAck = async () => {
    throw new Error('socket closed');
  };
  await h.approvals.handleInteractive(click(APPROVE_ACTION, '42'), badAck);
  await h.approvals.handleMessage({ channel_type: 'im', channel: DM, user: OWNER, text: 'status' }, badAck);
  assert.equal(h.logs.length, 2);
  assert.equal(h.decisions.length, 0);
});

test('DM commands from the owner are routed, and any other text is an instruction', async () => {
  const h = harness();
  const dm = (text: string, over: Record<string, unknown> = {}) => ({
    type: 'message',
    channel_type: 'im',
    channel: DM,
    user: OWNER,
    text,
    ts: '1700000000.000100',
    ...over,
  });
  await h.approvals.handleMessage(dm('pause'), h.ack);
  await h.approvals.handleMessage(dm('  Resume \n'), h.ack);
  await h.approvals.handleMessage(dm('STATUS'), h.ack);
  assert.deepEqual(h.commands, ['pause', 'resume', 'status']);
  assert.deepEqual(h.posts.map((p) => p.text), ['ran pause', 'ran resume', 'ran status']);
  assert.ok(h.posts.every((p) => p.channel === DM));

  // Slack encodes "&", "<" and ">" in message text. The instruction carries what the owner typed.
  await h.approvals.handleMessage(dm('  Tell <@U2> the deploy &amp; rollback are done, 1 &lt; 2 \n', { ts: '1700000001.000200' }), h.ack);
  assert.equal(h.commands.length, 3);
  assert.deepEqual(h.instructions, [{ text: 'Tell <@U2> the deploy & rollback are done, 1 < 2', ts: '1700000001.000200', channel: DM }]);
  assert.equal(h.posts[3]?.text, 'On it.');

  // No text, or no message ts to dedupe on: help, and nothing is queued.
  await h.approvals.handleMessage(dm('   '), h.ack);
  await h.approvals.handleMessage(dm('do a thing', { ts: undefined }), h.ack);
  assert.match(h.posts[4]?.text ?? '', /^Send an instruction in plain words, or one of the commands: pause, resume, status\./);
  assert.equal(h.posts[5]?.text, h.posts[4]?.text);

  await h.approvals.handleMessage(dm('x'.repeat(4001)), h.ack);
  assert.match(h.posts[6]?.text ?? '', /^That instruction is 4001 characters long\. The limit is 4000/);
  await h.approvals.handleMessage(dm('x'.repeat(4000)), h.ack);
  assert.equal(h.instructions.length, 2);

  // A hook that throws still answers the owner.
  await h.approvals.handleMessage(dm('explode'), h.ack);
  assert.equal(h.posts.at(-1)?.text, 'Could not take that instruction: store is closed');
  assert.equal(h.instructions.length, 2);
  assert.equal(h.acks.length, 9);
});

test('DMs from bots, edits, other users, and other channels are ignored', async () => {
  const h = harness();
  const ignored = [
    { channel_type: 'im', channel: DM, user: OWNER, text: 'pause', bot_id: 'B1' },
    { channel_type: 'im', channel: DM, user: OWNER, text: 'pause', subtype: 'message_changed' },
    { channel_type: 'im', channel: 'D_OTHER', user: 'U_OTHER', text: 'pause' },
    // Free text is an instruction only from the owner, in the owner's DM, as a plain new message.
    { channel_type: 'im', channel: DM, user: 'U_OTHER', text: 'send a message to #general saying hi', ts: '1.1' },
    { channel_type: 'im', channel: 'D_OTHER', user: 'U_OTHER', text: 'open an MR in billing-api', ts: '1.2' },
    { channel_type: 'im', channel: DM, user: OWNER, text: 'open an MR in billing-api', ts: '1.3', bot_id: 'B1' },
    { channel_type: 'im', channel: DM, user: OWNER, text: 'open an MR in billing-api', ts: '1.4', subtype: 'message_changed' },
    { channel_type: 'channel', channel: 'C1', user: OWNER, text: 'open an MR in billing-api', ts: '1.5' },
    { channel_type: 'im', channel: 'D_OTHER', user: OWNER, text: 'pause' },
    { channel_type: 'channel', channel: 'C1', user: OWNER, text: 'pause' },
    null,
  ];
  for (const event of ignored) await h.approvals.handleMessage(event, h.ack);
  assert.equal(h.acks.length, ignored.length);
  assert.equal(h.commands.length, 0);
  assert.equal(h.instructions.length, 0);
  assert.equal(h.posts.length, 0);
});
