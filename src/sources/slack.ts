import { compareTs } from '../slackApi.ts';
import type { Deps, SlackMention } from '../types.ts';

/** Mentions at or before this Slack timestamp are never handled: they happened before standin started watching. */
const SINCE_KEY = 'slack_since';
/** The cursor of the earlier poller, which read Slack through a model. Its value works as a starting point. */
const LEGACY_CURSOR_KEY = 'slack_cursor';
// Each poll looks back this far. Slack indexes messages for search with a delay, so a poll that only
// looked past the newest message it had seen could miss one that showed up in search late.
// Events are deduplicated by channel and ts, so seeing a message again does nothing.
const LOOKBACK_SECONDS = 86400;
// Anything dated in the future did not come from Slack's clock.
const CLOCK_SKEW_SECONDS = 60;
const MAX_TEXT = 40000;
const MAX_NAME = 200;
const MAX_URL = 500;

const CHANNEL_ID = /^[CDG][A-Z0-9]+$/;
const TS = /^\d+\.\d+$/;

function isText(value: string, max: number): boolean {
  return value.length > 0 && value.length <= max;
}

/** True when the permalink is a Slack link to the same channel and message the reply would go to. */
function permalinkMatches(value: string, channelId: string, ts: string, threadTs: string): boolean {
  if (!isText(value, MAX_URL)) return false;
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    return false;
  }
  if (url.protocol !== 'https:' || !url.hostname.endsWith('.slack.com')) return false;
  // The owner approves what the permalink shows, so it must be the place the reply goes.
  if (url.pathname !== `/archives/${channelId}/p${ts.replace('.', '')}`) return false;
  const thread = url.searchParams.get('thread_ts');
  return thread === null || thread === threadTs;
}

/** True when every field has the shape a reply needs. A message that fails this is skipped, not handled. */
export function isValidMention(m: SlackMention): boolean {
  return (
    m.channelId.length <= 32 &&
    CHANNEL_ID.test(m.channelId) &&
    m.ts.length <= 32 &&
    TS.test(m.ts) &&
    m.threadTs.length <= 32 &&
    TS.test(m.threadTs) &&
    m.channelName.length <= MAX_NAME &&
    isText(m.user, MAX_NAME) &&
    isText(m.text, MAX_TEXT) &&
    permalinkMatches(m.permalink, m.channelId, m.ts, m.threadTs)
  );
}

export async function pollSlack(deps: Deps): Promise<number> {
  const { config, store, slack, log } = deps;
  const nowSeconds = Date.now() / 1000;

  let since = store.getCursor(SINCE_KEY);
  if (since === null || !TS.test(since)) {
    const legacy = store.getCursor(LEGACY_CURSOR_KEY);
    // First run: start now, so mentions from before standin was watching are never answered.
    since = legacy !== null && TS.test(legacy) ? legacy : nowSeconds.toFixed(6);
    store.setCursor(SINCE_KEY, since);
  }
  const windowStart = (nowSeconds - LOOKBACK_SECONDS).toFixed(6);
  const afterTs = compareTs(since, windowStart) > 0 ? since : windowStart;
  const latestAllowed = (nowSeconds + CLOCK_SKEW_SECONDS).toFixed(6);

  const found = await slack.searchMentions([config.slack.ownerUserId, ...config.slack.groupIds], afterTs);
  let inserted = 0;
  let skipped = 0;
  for (const mention of found) {
    if (!isValidMention(mention) || compareTs(mention.ts, afterTs) <= 0 || compareTs(mention.ts, latestAllowed) > 0) {
      skipped += 1;
      continue;
    }
    if (store.insertEvent('slack_mention', `slack:${mention.channelId}:${mention.ts}`, { mention })) inserted += 1;
  }
  if (skipped > 0) log('slack poll skipped malformed mentions', { skipped });
  return inserted;
}
