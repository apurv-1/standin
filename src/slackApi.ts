import { WebClient } from '@slack/web-api';
import type { SlackLinkedThread, SlackMention, SlackReader, SlackThreadMessage } from './types.ts';

/** Calls one Slack Web API method with the owner's user token. */
export type SlackCall = (method: string, args: Record<string, unknown>) => Promise<Record<string, unknown>>;

/** A SlackCall on a WebClient. The client retries rate limits on its own, and throws on any Slack error. */
export function slackCall(userToken: string): SlackCall {
  const web = new WebClient(userToken);
  return async (method, args) => (await web.apiCall(method, args)) as unknown as Record<string, unknown>;
}

/**
 * The user token scopes standin reads Slack with, besides chat:write for posting approved replies.
 * The doctor checks the token against this list.
 */
export const USER_READ_SCOPES: readonly string[] = [
  'search:read',
  'channels:history',
  'groups:history',
  'im:history',
  'mpim:history',
  'channels:read',
  'groups:read',
  'users:read',
];

const SEARCH_PAGE_SIZE = 100;
// A poll only looks back about a day, so a few pages cover even a busy group.
const MAX_SEARCH_PAGES = 3;
const MAX_THREAD_MESSAGES = 50;
const MAX_TEXT = 4000;
const MAX_LIST_PAGES = 20;
const MAX_CANDIDATES = 5;

type Raw = Record<string, unknown>;

function record(value: unknown): Raw {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? (value as Raw) : {};
}

function str(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function list(value: unknown): Raw[] {
  return Array.isArray(value) ? value.map(record) : [];
}

/** Compares Slack timestamps without floats, which cannot hold all 16 digits. */
export function compareTs(a: string, b: string): number {
  const [aSec = '0', aFrac = ''] = a.split('.');
  const [bSec = '0', bFrac = ''] = b.split('.');
  const seconds = Number(aSec) - Number(bSec);
  if (seconds !== 0) return seconds;
  const width = Math.max(aFrac.length, bFrac.length);
  const left = aFrac.padEnd(width, '0');
  const right = bFrac.padEnd(width, '0');
  return left < right ? -1 : left > right ? 1 : 0;
}

/** The search query for mentions of one user ("U...") or user group ("S..."). */
export function mentionQuery(id: string, afterTs: string): string {
  // Slack's "after:" works on whole days and leaves out the named day, so the query starts two days back.
  // Messages at or before afterTs are dropped by timestamp afterwards.
  const seconds = Number(afterTs.split('.')[0]);
  const day = new Date((seconds - 2 * 86400) * 1000).toISOString().slice(0, 10);
  return `<@${id}> after:${day}`;
}

/** True when the raw message text really mentions the user or group, and not only a word that looks like it. */
export function mentions(text: string, id: string): boolean {
  // Search returns a group mention as <@S...>. Older messages and the events API write <!subteam^S...>.
  return text.includes(`<@${id}`) || (id.startsWith('S') && text.includes(`<!subteam^${id}`));
}

function threadTsOf(permalink: string, ts: string): string {
  try {
    return new URL(permalink).searchParams.get('thread_ts') ?? ts;
  } catch {
    return ts;
  }
}

/** Channel, message ts, and thread root of a Slack message permalink. Null for any other URL. */
export function parsePermalink(url: string): { channelId: string; ts: string; threadTs: string | null } | null {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return null;
  }
  if (parsed.protocol !== 'https:' || !parsed.hostname.endsWith('.slack.com')) return null;
  const path = /^\/archives\/([CDG][A-Z0-9]+)\/p(\d{10})(\d{6})$/.exec(parsed.pathname);
  if (!path) return null;
  const thread = parsed.searchParams.get('thread_ts');
  return {
    channelId: path[1] ?? '',
    ts: `${path[2]}.${path[3]}`,
    threadTs: thread !== null && /^\d+\.\d+$/.test(thread) ? thread : null,
  };
}

function personName(user: Raw): string {
  const profile = record(user.profile);
  return str(profile.display_name) || str(profile.real_name) || str(user.real_name) || str(user.name);
}

export function createSlackReader(call: SlackCall, ownerUserId: string): SlackReader {
  const names = new Map<string, string>();

  async function nameOf(userId: string): Promise<string> {
    const known = names.get(userId);
    if (known !== undefined) return known;
    let name = userId;
    try {
      name = personName(record((await call('users.info', { user: userId })).user)) || userId;
    } catch {
      // A missing name only makes the thread harder to read. The id stays.
    }
    names.set(userId, name);
    return name;
  }

  async function readThread(channelId: string, threadTs: string): Promise<SlackThreadMessage[]> {
    const response = await call('conversations.replies', { channel: channelId, ts: threadTs, limit: 200 });
    return toThread(list(response.messages).slice(-MAX_THREAD_MESSAGES));
  }

  /** Writes people and groups in message text as @name, so a model can tell who is meant. */
  async function readable(text: string): Promise<string> {
    // A group mention carries its handle only sometimes. Without it, the group id stands in.
    let out = text.replace(/<!subteam\^(S[A-Z0-9]+)(?:\|(@[^>]+))?>/g, (_m, id: string, handle?: string) => handle ?? `@group ${id}`);
    for (const id of new Set([...out.matchAll(/<@([UW][A-Z0-9]+)(?:\|[^>]*)?>/g)].map((m) => m[1] ?? ''))) {
      const name = await nameOf(id);
      out = out.replace(new RegExp(`<@${id}(?:\\|[^>]*)?>`, 'g'), `@${name}`);
    }
    return out;
  }

  async function toThread(messages: Raw[]): Promise<SlackThreadMessage[]> {
    const thread: SlackThreadMessage[] = [];
    for (const message of messages) {
      const userId = str(message.user);
      thread.push({
        user: userId === '' ? str(message.username) || 'unknown' : await nameOf(userId),
        ts: str(message.ts),
        text: (await readable(str(message.text))).slice(0, MAX_TEXT),
      });
    }
    return thread;
  }

  async function paged(method: string, args: Raw, key: string): Promise<Raw[]> {
    const items: Raw[] = [];
    let cursor = '';
    for (let page = 0; page < MAX_LIST_PAGES; page++) {
      const response = await call(method, { ...args, limit: 1000, ...(cursor ? { cursor } : {}) });
      items.push(...list(response[key]));
      cursor = str(record(response.response_metadata).next_cursor);
      if (cursor === '') break;
    }
    return items;
  }

  return {
    async searchMentions(ids, afterTs) {
      const found = new Map<string, SlackMention>();
      for (const id of ids) {
        for (let page = 1; page <= MAX_SEARCH_PAGES; page++) {
          const response = await call('search.messages', {
            query: mentionQuery(id, afterTs),
            sort: 'timestamp',
            sort_dir: 'desc',
            count: SEARCH_PAGE_SIZE,
            page,
          });
          const messages = record(response.messages);
          let reachedOld = false;
          for (const match of list(messages.matches)) {
            const ts = str(match.ts);
            if (compareTs(ts, afterTs) <= 0) {
              reachedOld = true;
              continue;
            }
            const text = str(match.text);
            if (str(match.user) === ownerUserId || !mentions(text, id)) continue;
            const channel = record(match.channel);
            const permalink = str(match.permalink);
            const key = `${str(channel.id)}:${ts}`;
            if (found.has(key)) continue;
            found.set(key, {
              channelId: str(channel.id),
              // A direct message has no channel name.
              channelName: channel.is_im === true ? '' : str(channel.name),
              ts,
              threadTs: threadTsOf(permalink, ts),
              // The display name, as people see it in Slack. Search only gives the handle.
              user: str(match.user) === '' ? str(match.username) : await nameOf(str(match.user)),
              text,
              permalink,
            });
          }
          // Results come newest first, so an old one means every later page is old too.
          if (reachedOld || page >= Number(record(messages.paging).pages ?? 1)) break;
        }
      }
      return [...found.values()].sort((a, b) => compareTs(a.ts, b.ts));
    },

    readThread,

    async readLink(url) {
      const link = parsePermalink(url);
      if (link === null) return null;
      const threadTs = link.threadTs ?? link.ts;
      const info = record((await call('conversations.info', { channel: link.channelId })).channel);
      const thread = await readThread(link.channelId, threadTs);
      const linked: SlackLinkedThread = {
        url,
        channelId: link.channelId,
        channelName: info.is_im === true || info.is_mpim === true ? '' : `#${str(info.name)}`,
        ts: link.ts,
        threadTs,
        thread,
      };
      return linked;
    },

    async readRecent(channelId, beforeTs, limit) {
      const response = await call('conversations.history', { channel: channelId, latest: beforeTs, inclusive: false, limit });
      // History comes newest first.
      return toThread(list(response.messages).reverse());
    },

    async findDestination(target) {
      const wanted = target.trim();
      // A reference the owner pasted or picked in Slack already carries the id.
      const channelRef = /^<#([CG][A-Z0-9]+)(?:\|([^>]*))?>$/.exec(wanted);
      if (channelRef) {
        const id = channelRef[1] ?? '';
        const name = channelRef[2] || str(record((await call('conversations.info', { channel: id })).channel).name);
        return { found: true, channelId: id, channelName: `#${name || id}` };
      }
      const userRef = /^<@([UW][A-Z0-9]+)(?:\|([^>]*))?>$/.exec(wanted);
      if (userRef) {
        const id = userRef[1] ?? '';
        return { found: true, channelId: id, channelName: userRef[2] || (await nameOf(id)) };
      }

      const name = wanted.replace(/^[#@]/, '').toLowerCase();
      if (name === '') return { found: false, note: 'The instruction names no channel or person.' };
      const channels = wanted.startsWith('@')
        ? []
        : (await paged('conversations.list', { types: 'public_channel,private_channel', exclude_archived: true }, 'channels'))
            .filter((channel) => str(channel.name).toLowerCase() === name)
            .map((channel) => ({ id: str(channel.id), label: `#${str(channel.name)}` }));
      let people: Array<{ id: string; label: string }> = [];
      if (!wanted.startsWith('#')) {
        const active = (await paged('users.list', {}, 'members')).filter(
          (user) => user.deleted !== true && user.is_bot !== true && str(user.id) !== 'USLACKBOT',
        );
        const labelled = active.map((user) => ({ id: str(user.id), label: personName(user), user }));
        const fields = (user: Raw): string[] => {
          const profile = record(user.profile);
          return [str(user.name), str(user.real_name), str(profile.real_name), str(profile.display_name)].map((v) => v.toLowerCase());
        };
        people = labelled.filter((p) => fields(p.user).includes(name));
        // "tell Priya" names someone by first name only.
        if (people.length === 0) people = labelled.filter((p) => fields(p.user).some((v) => v.split(/\s+/)[0] === name));
      }

      const matches = [...channels, ...people];
      if (matches.length === 1) {
        const only = matches[0] as { id: string; label: string };
        return { found: true, channelId: only.id, channelName: only.label };
      }
      if (matches.length === 0) return { found: false, note: `I found no Slack channel or person named "${wanted}", so nothing was drafted.` };
      const shown = matches.slice(0, MAX_CANDIDATES).map((m) => m.label).join(', ');
      return {
        found: false,
        note: `"${wanted}" matches more than one destination (${shown}), so nothing was drafted. Name the channel with # or pick the person in Slack.`,
      };
    },
  } satisfies SlackReader;
}

