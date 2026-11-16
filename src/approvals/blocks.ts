import type { ActionKind, Proposal } from '../types.ts';

export const APPROVE_ACTION = 'standin_approve';
export const REJECT_ACTION = 'standin_reject';
export const EDIT_ACTION = 'standin_edit';
export const EDIT_CALLBACK = 'standin_edit_modal';
export const EDIT_BLOCK = 'standin_body';
export const EDIT_INPUT = 'standin_body_input';

/** Slack rejects a section whose text is longer than this. The same cap applies to a modal text input. */
export const SLACK_TEXT_LIMIT = 3000;
const HEADER_LIMIT = 150;
// Room kept free in a section for the code fences and the truncation note.
const SECTION_OVERHEAD = 120;
// A 4000 character reply needs at most 7 sections even when every character is escaped. Slack allows 50 blocks per message,
// and the other blocks of a proposal (header, summary, context, destination, diff stat, buttons) stay far below the rest.
const MAX_BODY_SECTIONS = 10;

export interface PlainText {
  type: 'plain_text';
  text: string;
}

export interface Mrkdwn {
  type: 'mrkdwn';
  text: string;
  /** True stops Slack from turning bare URLs, channel names, and @mentions in the text into live ones. */
  verbatim: true;
}

export interface Button {
  type: 'button';
  action_id: string;
  text: PlainText;
  value: string;
  style?: 'primary' | 'danger';
}

export type Block =
  | { type: 'header'; text: PlainText }
  | { type: 'section'; text: Mrkdwn }
  | { type: 'context'; elements: Mrkdwn[] }
  | { type: 'actions'; elements: Button[] };

export interface ModalView {
  type: 'modal';
  callback_id: string;
  private_metadata: string;
  title: PlainText;
  submit: PlainText;
  close: PlainText;
  blocks: {
    type: 'input';
    block_id: string;
    label: PlainText;
    element: {
      type: 'plain_text_input';
      action_id: string;
      multiline: true;
      initial_value: string;
    };
  }[];
}

export interface SlackMessage {
  /** Notification and fallback text. */
  text: string;
  blocks: Block[];
}

const KIND_LABELS: Record<ActionKind, string> = {
  mr_push_fix: 'Push fix commit',
  mr_approve: 'Approve merge request',
  mr_review_comments: 'Post review comments',
  gitlab_note: 'Post GitLab comment',
  slack_reply: 'Post in Slack as you',
  mr_open: 'Open merge request',
};

const STATUS_LABELS: Record<Proposal['status'], string> = {
  pending: 'Waiting for you',
  approved: 'Working on it',
  executed: 'Done',
  failed: 'Failed',
  rejected: 'Rejected',
};

const ESCAPES: Record<string, string> = { '&': '&amp;', '<': '&lt;', '>': '&gt;' };

/**
 * Escapes the three characters Slack treats as control characters, so untrusted text cannot
 * produce mentions like <!channel> or links.
 */
export function escapeMrkdwn(text: string): string {
  return text.replace(/[&<>]/g, (ch) => ESCAPES[ch] ?? ch);
}

/**
 * Escapes and cuts so the escaped result is at most `max` long, without splitting an entity or a surrogate pair.
 * `used` is how much of `raw` the result covers.
 */
function escapeToFit(raw: string, max: number): { text: string; used: number; truncated: boolean } {
  let out = '';
  let used = 0;
  for (const ch of raw) {
    const piece = ESCAPES[ch] ?? ch;
    if (out.length + piece.length > max) return { text: out, used, truncated: true };
    out += piece;
    used += ch.length;
  }
  return { text: out, used, truncated: false };
}

function mrkdwn(text: string): Mrkdwn {
  return { type: 'mrkdwn', text, verbatim: true };
}

function truncationNote(total: number): string {
  return `\n_Truncated. The full text is ${total} characters long._`;
}

/** A section that shows untrusted text as Slack formatted text. Null when there is nothing to show. */
function textSection(raw: string): Block | null {
  const trimmed = raw.trim();
  if (trimmed === '') return null;
  const fit = escapeToFit(trimmed, SLACK_TEXT_LIMIT - SECTION_OVERHEAD);
  return { type: 'section', text: mrkdwn(fit.text + (fit.truncated ? truncationNote(trimmed.length) : '')) };
}

/** Trims, and breaks up triple backticks with a zero width space, because they would close the code block early. */
function fenceSafe(raw: string): string {
  return raw.trim().replace(/``(?=`)/g, '``​');
}

/** A section that shows untrusted text verbatim in a code block. Text that does not fit is cut, with a note. */
function codeSection(raw: string): Block {
  const safe = fenceSafe(raw);
  if (safe === '') return { type: 'section', text: mrkdwn('_(empty)_') };
  const fit = escapeToFit(safe, SLACK_TEXT_LIMIT - SECTION_OVERHEAD);
  const note = fit.truncated ? truncationNote(raw.trim().length) : '';
  return { type: 'section', text: mrkdwn('```\n' + fit.text + '\n```' + note) };
}

/**
 * Sections that together show all of an untrusted text verbatim, each in its own code block.
 * Null when the text needs more than `maxSections` sections.
 */
function codeSections(raw: string, maxSections: number): Block[] | null {
  let rest = fenceSafe(raw);
  if (rest === '') return [codeSection(raw)];
  const blocks: Block[] = [];
  while (rest !== '') {
    if (blocks.length === maxSections) return null;
    const fit = escapeToFit(rest, SLACK_TEXT_LIMIT - SECTION_OVERHEAD);
    blocks.push({ type: 'section', text: mrkdwn('```\n' + fit.text + '\n```') });
    rest = rest.slice(fit.used);
  }
  return blocks;
}

/** Shows a short untrusted value such as a name or a branch as inline code, on one line. */
function inlineCode(raw: string, max: number): string {
  const oneLine = raw.replace(/`/g, '').replace(/\s+/g, ' ').trim().slice(0, max);
  return oneLine === '' ? '_(empty)_' : `\`${escapeMrkdwn(oneLine)}\``;
}

/** All of an untrusted text in code blocks, or its start with `complete` false when it is too long to show in full. */
function fullText(raw: string): { blocks: Block[]; complete: boolean } {
  const all = codeSections(raw, MAX_BODY_SECTIONS);
  return all ? { blocks: all, complete: true } : { blocks: [codeSection(raw)], complete: false };
}

/** Returns a Slack link for an http(s) URL, or null. Characters that would end the link early are encoded. */
function safeLink(url: string, label: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return null;
  }
  if (parsed.protocol !== 'https:' && parsed.protocol !== 'http:') return null;
  const href = parsed.href.replace(/[<>|&]/g, (ch) => (ch === '&' ? '&amp;' : encodeURIComponent(ch)));
  if (href.length > 2000) return null;
  return `<${href}|${label}>`;
}

function contextBlock(proposal: Proposal, extra: string[] = []): Block {
  const parts = [KIND_LABELS[proposal.kind], ...extra];
  const link = safeLink(proposal.url, 'Open context');
  if (link) parts.push(link);
  return { type: 'context', elements: [mrkdwn(parts.join('  |  '))] };
}

/**
 * What approving would do. For a text proposal that is the whole text that will be posted.
 * `complete` is false when that text is too long to show in full, so the owner must not approve it from the DM.
 */
function previewBlocks(proposal: Proposal): { blocks: Block[]; complete: boolean } {
  switch (proposal.kind) {
    case 'mr_push_fix':
      return {
        blocks: [codeSection(`${proposal.payload.commitMessage.trim()}\n\n${proposal.payload.diffStat.trim()}`)],
        complete: true,
      };
    case 'mr_approve': {
      const sha = escapeMrkdwn(proposal.payload.sha.replace(/`/g, '').slice(0, 64));
      return { blocks: [{ type: 'section', text: mrkdwn(`Approves at commit \`${sha}\``) }], complete: true };
    }
    case 'mr_review_comments':
    case 'gitlab_note':
      return fullText(proposal.payload.body);
    case 'slack_reply': {
      const { channelId, channelName, threadTs } = proposal.payload;
      // The id is always shown: it is what the post goes to, and the name next to it came from a model.
      const where = channelName === null ? inlineCode(channelId, 40) : `${inlineCode(channelName, 80)} (${inlineCode(channelId, 40)})`;
      const what = threadTs === null ? 'New message to' : 'Thread reply in';
      const body = fullText(proposal.payload.body);
      return { blocks: [{ type: 'section', text: mrkdwn(`${what} ${where}`) }, ...body.blocks], complete: body.complete };
    }
    case 'mr_open': {
      const { projectPath, sourceBranch, targetBranch, title, description, commitSha, diffStat } = proposal.payload;
      const lines = [
        `Opens a merge request in ${inlineCode(projectPath, 200)}`,
        `${inlineCode(sourceBranch, 255)} -&gt; ${inlineCode(targetBranch, 255)}`,
        commitSha === null ? 'The source branch already exists. Nothing is pushed.' : 'Pushes the commit below as a new branch first.',
      ];
      const text = fullText(`${title.trim()}\n\n${description.trim()}`);
      const blocks: Block[] = [{ type: 'section', text: mrkdwn(lines.join('\n')) }, ...text.blocks];
      if (diffStat !== null && diffStat.trim() !== '') blocks.push(codeSection(diffStat));
      return { blocks, complete: text.complete };
    }
  }
}

/** The text the owner may edit before approving, or null for kinds that have none. */
export function editableBody(proposal: Proposal): string | null {
  switch (proposal.kind) {
    case 'mr_review_comments':
    case 'gitlab_note':
    case 'slack_reply':
      return proposal.payload.body;
    case 'mr_push_fix':
    case 'mr_approve':
    case 'mr_open':
      return null;
  }
}

function plainTitle(title: string): string {
  const oneLine = title.replace(/\s+/g, ' ').trim() || 'Untitled proposal';
  return oneLine.length > HEADER_LIMIT ? `${oneLine.slice(0, HEADER_LIMIT - 3)}...` : oneLine;
}

/**
 * The DM that asks the owner to approve, reject, or edit a proposal.
 * It shows everything that approving would post. Text too long for that can only be rejected.
 */
export function approvalMessage(proposal: Proposal): SlackMessage {
  const title = plainTitle(proposal.title);
  const value = String(proposal.id);
  const preview = previewBlocks(proposal);
  const approve: Button = { type: 'button', action_id: APPROVE_ACTION, text: { type: 'plain_text', text: 'Approve' }, value, style: 'primary' };
  const reject: Button = { type: 'button', action_id: REJECT_ACTION, text: { type: 'plain_text', text: 'Reject' }, value, style: 'danger' };
  const buttons = preview.complete ? [approve, reject] : [reject];
  if (preview.complete && editableBody(proposal) !== null) {
    buttons.push({ type: 'button', action_id: EDIT_ACTION, text: { type: 'plain_text', text: 'Edit' }, value });
  }

  const blocks: Block[] = [{ type: 'header', text: { type: 'plain_text', text: title } }];
  const summary = textSection(proposal.summary);
  if (summary) blocks.push(summary);
  blocks.push(contextBlock(proposal), ...preview.blocks);
  if (!preview.complete) {
    blocks.push({
      type: 'section',
      text: mrkdwn('_This text is too long to show in full here, so it cannot be approved from Slack. Reject it, or post it yourself._'),
    });
  }
  blocks.push({ type: 'actions', elements: buttons });
  return { text: `Approval needed: ${escapeMrkdwn(title)}`, blocks };
}

/** The state of a decided proposal. Has no buttons, so it replaces the approval DM once the owner or policy decided. */
export function outcomeMessage(proposal: Proposal): SlackMessage {
  const headline = `${STATUS_LABELS[proposal.status]}: ${escapeMrkdwn(plainTitle(proposal.title))}`;
  const blocks: Block[] = [{ type: 'section', text: mrkdwn(`*${STATUS_LABELS[proposal.status]}:* ${escapeMrkdwn(plainTitle(proposal.title))}`) }];
  if (proposal.result !== null && proposal.result.trim() !== '') blocks.push(codeSection(proposal.result));
  blocks.push(contextBlock(proposal, proposal.policy === 'auto' ? ['Automatic'] : []));
  return { text: headline, blocks };
}

/** Shown from the moment the owner approves until the outcome arrives. Has no buttons, so a second tap is not possible. */
export function workingMessage(proposal: Proposal): SlackMessage {
  return outcomeMessage({ ...proposal, status: 'approved' });
}

/** The modal behind the Edit button. Submitting it approves the proposal with the edited text. */
export function editModal(proposalId: number, body: string): ModalView {
  return {
    type: 'modal',
    callback_id: EDIT_CALLBACK,
    private_metadata: String(proposalId),
    title: { type: 'plain_text', text: 'Edit before sending' },
    submit: { type: 'plain_text', text: 'Approve' },
    close: { type: 'plain_text', text: 'Cancel' },
    blocks: [
      {
        type: 'input',
        block_id: EDIT_BLOCK,
        label: { type: 'plain_text', text: 'Text to post' },
        element: { type: 'plain_text_input', action_id: EDIT_INPUT, multiline: true, initial_value: body },
      },
    ],
  };
}
