import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createSlackReader, mentionQuery, mentions, parsePermalink } from '../src/slackApi.ts';
import type { SlackCall } from '../src/slackApi.ts';
import { pollSlack } from '../src/sources/slack.ts';
import type { Deps, SlackMention, SlackReader, Store } from '../src/types.ts';

const OWNER = 'U0OWNER';
const GROUP = 'S0UI';

function fakeCall(handlers: Record<string, (args: Record<string, unknown>) => Record<string, unknown>>) {
  const calls: Array<{ method: string; args: Record<string, unknown> }> = [];
  const call: SlackCall = async (method, args) => {
    calls.push({ method, args });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected Slack call ${method}`);
    return handler(args);
  };
  return { call, calls };
}

function match(ts: string, extra: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ts,
    user: 'U0PRIYA',
    username: 'priya',
    text: `<@${OWNER}> can you look?`,
    channel: { id: 'C0DEV', name: 'dev', is_im: false },
    permalink: `https://acme.slack.com/archives/C0DEV/p${ts.replace('.', '')}`,
    ...extra,
  };
}

test('mentionQuery searches two days back from the starting point', () => {
  assert.equal(mentionQuery(OWNER, '1700000000.000100'), `<@${OWNER}> after:2023-11-12`);
});

test('mentions tells a real user or group mention from look-alike text', () => {
  assert.ok(mentions(`hi <@${OWNER}>`, OWNER));
  assert.ok(mentions(`hi <@${OWNER}|apurv>`, OWNER));
  assert.ok(mentions(`cc <!subteam^${GROUP}|@ui>`, GROUP));
  assert.ok(!mentions(`the word ${OWNER}`, OWNER));
  assert.ok(mentions(`<@${GROUP}> heads up`, GROUP));
  assert.ok(!mentions(`<@${OWNER}>`, GROUP));
});

test('searchMentions keeps newer mentions of each id once, oldest first, without the owner or old messages', async () => {
  const { call, calls } = fakeCall({
    'search.messages': (args) => {
      const query = String(args.query);
      if (query.startsWith(`<@${OWNER}>`)) {
        return {
          messages: {
            paging: { pages: 1 },
            matches: [
              match('1700000300.000100'),
              // The owner's own message is never something to answer.
              match('1700000250.000100', { user: OWNER }),
              // Text that only looks like a mention.
              match('1700000200.000100', { text: `about ${OWNER}` }),
              // At or before the starting point.
              match('1700000000.000100'),
            ],
          },
        };
      }
      return {
        messages: {
          paging: { pages: 1 },
          matches: [
            // Also mentions the owner: returned once.
            match('1700000300.000100', { text: `<!subteam^${GROUP}> and <@${OWNER}>` }),
            match('1700000100.000100', {
              text: `<!subteam^${GROUP}|@ui> heads up`,
              username: '',
              user: 'U0RAVI',
              channel: { id: 'D0DM', name: 'U0RAVI', is_im: true },
              permalink: 'https://acme.slack.com/archives/D0DM/p1700000100000100?thread_ts=1700000050.000100&cid=D0DM',
            }),
          ],
        },
      };
    },
    'users.info': (args) => ({ user: { profile: { display_name: args.user === 'U0RAVI' ? 'Ravi' : 'Priya' } } }),
  });

  const found = await createSlackReader(call, OWNER).searchMentions([OWNER, GROUP], '1700000000.000100');
  assert.deepEqual(
    found.map((m) => [m.ts, m.threadTs, m.channelName, m.user]),
    [
      ['1700000100.000100', '1700000050.000100', '', 'Ravi'],
      ['1700000300.000100', '1700000300.000100', 'dev', 'Priya'],
    ],
  );
  assert.deepEqual(
    calls.filter((c) => c.method === 'search.messages').map((c) => [c.args.query, c.args.sort, c.args.sort_dir]),
    [
      [`<@${OWNER}> after:2023-11-12`, 'timestamp', 'desc'],
      [`<@${GROUP}> after:2023-11-12`, 'timestamp', 'desc'],
    ],
  );
});

test('searchMentions stops paging once results reach the starting point', async () => {
  const pages: number[] = [];
  const { call } = fakeCall({
    'search.messages': (args) => {
      pages.push(Number(args.page));
      return args.page === 1
        ? { messages: { paging: { pages: 3 }, matches: [match('1700000300.000100')] } }
        : { messages: { paging: { pages: 3 }, matches: [match('1700000200.000100'), match('1699999999.000100')] } };
    },
  });
  const found = await createSlackReader(call, OWNER).searchMentions([OWNER], '1700000000.000100');
  assert.equal(found.length, 2);
  assert.deepEqual(pages, [1, 2]);
});

test('readThread names each sender once and keeps the last 50 messages', async () => {
  const messages = Array.from({ length: 60 }, (_, i) => ({ user: i % 2 ? 'U0A' : 'U0B', ts: `17000000${String(i).padStart(2, '0')}.000100`, text: `m${i}` }));
  const { call, calls } = fakeCall({
    'conversations.replies': () => ({ messages: [...messages, { username: 'deploy-bot', ts: '1700000099.000100', text: 'bot' }] }),
    'users.info': (args) => ({ user: { real_name: args.user === 'U0A' ? 'Ann' : 'Bob' } }),
  });
  const thread = await createSlackReader(call, OWNER).readThread('C0DEV', '1700000000.000100');
  assert.equal(thread.length, 50);
  assert.deepEqual(thread.at(-1), { user: 'deploy-bot', ts: '1700000099.000100', text: 'bot' });
  // The last 50 of 61 start at message 11, which U0A sent.
  assert.equal(thread[0]?.user, 'Ann');
  assert.equal(calls.filter((c) => c.method === 'users.info').length, 2);
});

test('findDestination takes ids from Slack references, and resolves names only when exactly one matches', async () => {
  const { call } = fakeCall({
    'conversations.info': () => ({ channel: { name: 'backend' } }),
    'conversations.list': (args) =>
      args.cursor
        ? { channels: [{ id: 'C0ALERTS', name: 'backend-alerts' }] }
        : { channels: [{ id: 'C0BACKEND', name: 'backend' }, { id: 'C0PRIYA', name: 'priya' }], response_metadata: { next_cursor: 'next' } },
    'users.list': () => ({
      members: [
        { id: 'U0PRIYA', name: 'priya.s', real_name: 'Priya Sharma', profile: { display_name: 'Priya' } },
        { id: 'U0RAVI', name: 'ravi.kumar', real_name: 'Ravi Kumar', profile: {} },
        { id: 'U0RAVI2', name: 'ravi.k', real_name: 'Ravi Krishnan', profile: {} },
        { id: 'U0GONE', name: 'gone', real_name: 'Gone', deleted: true, profile: {} },
      ],
    }),
  });
  const reader = createSlackReader(call, OWNER);

  assert.deepEqual(await reader.findDestination('<#C0BACKEND|backend>'), { found: true, channelId: 'C0BACKEND', channelName: '#backend' });
  assert.deepEqual(await reader.findDestination('<#C0BACKEND>'), { found: true, channelId: 'C0BACKEND', channelName: '#backend' });
  assert.deepEqual(await reader.findDestination('<@U0PRIYA|Priya>'), { found: true, channelId: 'U0PRIYA', channelName: 'Priya' });
  assert.deepEqual(await reader.findDestination('#backend'), { found: true, channelId: 'C0BACKEND', channelName: '#backend' });
  assert.deepEqual(await reader.findDestination('Ravi Kumar'), { found: true, channelId: 'U0RAVI', channelName: 'Ravi Kumar' });
  assert.deepEqual(await reader.findDestination('@priya'), { found: true, channelId: 'U0PRIYA', channelName: 'Priya' });

  // "priya" is both a channel and a person, and "ravi" is the first name of two people.
  for (const target of ['priya', 'Ravi']) {
    const result = await reader.findDestination(target);
    assert.equal(result.found, false);
    assert.ok(!result.found && /matches more than one destination/.test(result.note));
  }
  const none = await reader.findDestination('#nowhere');
  assert.ok(!none.found && /found no Slack channel or person named "#nowhere"/.test(none.note));
  const gone = await reader.findDestination('gone');
  assert.equal(gone.found, false);
});

test('parsePermalink reads channel, message, and thread from Slack links only', () => {
  assert.deepEqual(parsePermalink('https://acme.slack.com/archives/C0PLAT/p1795494211595039?thread_ts=1795492541.995079&cid=C0PLAT'), {
    channelId: 'C0PLAT',
    ts: '1795494211.595039',
    threadTs: '1795492541.995079',
  });
  assert.deepEqual(parsePermalink('https://acme.slack.com/archives/D0DM/p1795494211595039'), { channelId: 'D0DM', ts: '1795494211.595039', threadTs: null });
  assert.equal(parsePermalink('https://evil.example.com/archives/C0PLAT/p1795494211595039'), null);
  assert.equal(parsePermalink('http://acme.slack.com/archives/C0PLAT/p1795494211595039'), null);
  assert.equal(parsePermalink('not a url'), null);
});

test('readLink reads the whole thread of the linked message, and readRecent returns history oldest first', async () => {
  const { call, calls } = fakeCall({
    'conversations.info': () => ({ channel: { name: 'platform-engg' } }),
    'conversations.replies': () => ({
      messages: [
        { user: 'U0R', ts: '1795492541.995079', text: 'root' },
        { user: 'U0A', ts: '1795494211.595039', text: '<@U0R> / <!subteam^S0UI|@ui> please check, <@U0R|rajeev> <!subteam^S0WEB>' },
      ],
    }),
    'conversations.history': () => ({ messages: [{ user: 'U0A', ts: '2.0', text: 'newer' }, { user: 'U0R', ts: '1.0', text: 'older' }] }),
    'users.info': (args) => ({ user: { real_name: args.user === 'U0A' ? 'Ashwani' : 'Rajeev' } }),
  });
  const reader = createSlackReader(call, OWNER);
  const url = 'https://acme.slack.com/archives/C0PLAT/p1795494211595039?thread_ts=1795492541.995079';
  const link = await reader.readLink(url);
  assert.deepEqual(link, {
    url,
    channelId: 'C0PLAT',
    channelName: '#platform-engg',
    ts: '1795494211.595039',
    threadTs: '1795492541.995079',
    thread: [
      { user: 'Rajeev', ts: '1795492541.995079', text: 'root' },
      { user: 'Ashwani', ts: '1795494211.595039', text: '@Rajeev / @ui please check, @Rajeev @group S0WEB' },
    ],
  });
  assert.equal(await reader.readLink('https://example.com/x'), null);
  assert.deepEqual((await reader.readRecent('D0OWNER', '3.0', 12)).map((m) => m.text), ['older', 'newer']);
  assert.deepEqual(calls.find((c) => c.method === 'conversations.history')?.args, { channel: 'D0OWNER', latest: '3.0', inclusive: false, limit: 12 });
});

// ---------- pollSlack ----------

function fakeStore() {
  const cursors = new Map<string, string>();
  const keys: string[] = [];
  const store = {
    getCursor: (key: string) => cursors.get(key) ?? null,
    setCursor: (key: string, value: string) => {
      cursors.set(key, value);
    },
    insertEvent: (_kind: string, key: string) => {
      if (keys.includes(key)) return null;
      keys.push(key);
      return { id: keys.length };
    },
  } as unknown as Store;
  return { store, cursors, keys };
}

function nowTs(offsetSeconds: number): string {
  return `${Math.floor(Date.now() / 1000) + offsetSeconds}.000100`;
}

function mention(ts: string, extra: Partial<SlackMention> = {}): SlackMention {
  return {
    channelId: 'C0DEV',
    channelName: 'dev',
    ts,
    threadTs: ts,
    user: 'Priya',
    text: 'can you look?',
    permalink: `https://acme.slack.com/archives/C0DEV/p${ts.replace('.', '')}`,
    ...extra,
  };
}

function pollDeps(store: Store, found: SlackMention[], seen: Array<{ ids: string[]; afterTs: string }>) {
  const logs: string[] = [];
  const slack: Partial<SlackReader> = {
    searchMentions: async (ids, afterTs) => {
      seen.push({ ids, afterTs });
      return found;
    },
  };
  const deps = {
    config: { slack: { ownerUserId: OWNER, groupIds: [GROUP] } },
    store,
    slack,
    log: (message: string) => logs.push(message),
  } as unknown as Deps;
  return { deps, logs };
}

test('pollSlack starts at the first poll, so earlier mentions are never answered', async () => {
  const { store, cursors } = fakeStore();
  const seen: Array<{ ids: string[]; afterTs: string }> = [];
  assert.equal(await pollSlack(pollDeps(store, [], seen).deps), 0);
  const since = cursors.get('slack_since') ?? '';
  assert.ok(Math.abs(Number(since) - Date.now() / 1000) < 5);
  assert.deepEqual(seen, [{ ids: [OWNER, GROUP], afterTs: since }]);
});

test('pollSlack takes over the old cursor, and looks back at most a day', async () => {
  const legacy = fakeStore();
  legacy.cursors.set('slack_cursor', nowTs(-600));
  const seen: Array<{ ids: string[]; afterTs: string }> = [];
  await pollSlack(pollDeps(legacy.store, [], seen).deps);
  assert.equal(legacy.cursors.get('slack_since'), legacy.cursors.get('slack_cursor'));
  assert.equal(seen[0]?.afterTs, legacy.cursors.get('slack_cursor'));

  const old = fakeStore();
  old.cursors.set('slack_since', nowTs(-7 * 86400));
  await pollSlack(pollDeps(old.store, [], seen).deps);
  const age = Date.now() / 1000 - Number(seen[1]?.afterTs);
  assert.ok(age > 86390 && age < 86410);
});

test('pollSlack inserts each valid mention once and skips malformed or future ones', async () => {
  const { store, cursors, keys } = fakeStore();
  cursors.set('slack_since', nowTs(-600));
  const good = mention(nowTs(-60));
  const found = [
    good,
    mention(nowTs(-30), { permalink: 'https://evil.example.com/x' }),
    mention(nowTs(-20), { channelId: 'not-a-channel' }),
    mention(nowTs(3600)),
  ];
  const { deps, logs } = pollDeps(store, found, []);
  assert.equal(await pollSlack(deps), 1);
  assert.deepEqual(keys, [`slack:C0DEV:${good.ts}`]);
  assert.deepEqual(logs, ['slack poll skipped malformed mentions']);
  // The next poll sees the same mention again and does nothing with it.
  assert.equal(await pollSlack(pollDeps(store, [good], []).deps), 0);
});

test('pollSlack lets a Slack error reach the poller, so it is logged and not mistaken for "no mentions"', async () => {
  const { store } = fakeStore();
  const deps = {
    config: { slack: { ownerUserId: OWNER, groupIds: [] } },
    store,
    slack: { searchMentions: async () => Promise.reject(new Error('missing_scope')) },
    log: () => {},
  } as unknown as Deps;
  await assert.rejects(pollSlack(deps), /missing_scope/);
});
