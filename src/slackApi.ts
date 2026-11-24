import { WebClient } from '@slack/web-api';
import type { SlackMention, SlackReader, SlackThreadMessage } from './types.ts';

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

    async readThread(channelId, threadTs) {
      const response = await call('conversations.replies', { channel: channelId, ts: threadTs, limit: 200 });
      const thread: SlackThreadMessage[] = [];
      for (const message of list(response.messages).slice(-MAX_THREAD_MESSAGES)) {
        const userId = str(message.user);
        thread.push({
          user: userId === '' ? str(message.username) || 'unknown' : await nameOf(userId),
          ts: str(message.ts),
          text: str(message.text).slice(0, MAX_TEXT),
        });
      }
      return thread;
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

