import { SocketModeClient } from '@slack/socket-mode';
import { WebClient } from '@slack/web-api';
import { log } from '../log.ts';
import type { Config, Notifier, NotifierHooks, Proposal, Store } from '../types.ts';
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
  editableBody,
  escapeMrkdwn,
  outcomeMessage,
  workingMessage,
} from './blocks.ts';
import type { Block, ModalView, SlackMessage } from './blocks.ts';

/** The few Slack calls the approval flow needs. Small so tests can fake it. */
export interface SlackClient {
  /** Posts a message and returns its ts. */
  postMessage(channel: string, text: string, blocks?: Block[]): Promise<string>;
  updateMessage(channel: string, ts: string, text: string, blocks: Block[]): Promise<void>;
  openView(triggerId: string, view: ModalView): Promise<void>;
}

export type Ack = (response?: Record<string, unknown>) => Promise<void>;

export interface ApprovalsContext {
  client: SlackClient;
  store: Store;
  hooks: NotifierHooks;
  ownerUserId: string;
  /** The DM channel between the bot and the owner. */
  dmChannel: string;
  log: (message: string, extra?: Record<string, unknown>) => void;
}

export interface Approvals {
  requestApproval(proposal: Proposal): Promise<void>;
  reportOutcome(proposal: Proposal): Promise<void>;
  say(text: string): Promise<void>;
  /** Handles a Socket Mode "interactive" payload: button clicks and modal submissions. Never throws. */
  handleInteractive(body: unknown, ack: Ack): Promise<void>;
  /** Handles a "message" event. Never throws. */
  handleMessage(event: unknown, ack: Ack): Promise<void>;
}

const HELP_TEXT =
  'Send an instruction in plain words, or one of the commands: pause, resume, status. Use the buttons on a proposal to approve, reject, or edit it.';
const MAX_INSTRUCTION_CHARS = 4000;

/**
 * Slack delivers message text with "&", "<" and ">" encoded. An instruction is plain words for a model, and its
 * exact wording can end up in a message that is escaped again when posted, so the encoding is undone here.
 */
function decodeSlackText(text: string): string {
  return text.replaceAll('&lt;', '<').replaceAll('&gt;', '>').replaceAll('&amp;', '&');
}

function record(value: unknown): Record<string, unknown> | null {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** Accepts only a plain positive integer such as "42". Anything else came from a forged or broken payload. */
export function parseProposalId(value: unknown): number | null {
  if (typeof value !== 'string' || !/^[1-9]\d*$/.test(value)) return null;
  const id = Number(value);
  return Number.isSafeInteger(id) ? id : null;
}

export function createApprovals(ctx: ApprovalsContext): Approvals {
  const { client, store, hooks, ownerUserId, dmChannel } = ctx;

  /** Posts plain text. Callers pass error and model text, so it must never render as links or mentions. */
  async function say(text: string): Promise<void> {
    await client.postMessage(dmChannel, escapeMrkdwn(text));
  }

  /** Replaces the proposal's DM. A failure is logged, because the decision itself matters more than its display. */
  async function showInDm(proposal: Proposal, message: SlackMessage): Promise<void> {
    if (!proposal.slackChannel || !proposal.slackTs) return;
    try {
      await client.updateMessage(proposal.slackChannel, proposal.slackTs, message.text, message.blocks);
    } catch (err) {
      ctx.log('approvals: could not update the approval message', { proposalId: proposal.id, error: errorText(err) });
    }
  }

  /** Makes the DM show what the store says: the buttons while pending, otherwise the state without buttons. */
  async function showCurrentState(id: number): Promise<void> {
    const proposal = store.getProposal(id);
    if (!proposal) return;
    await showInDm(proposal, proposal.status === 'pending' ? approvalMessage(proposal) : outcomeMessage(proposal));
  }

  async function decide(id: number, decision: 'approve' | 'reject', editedBody?: string): Promise<void> {
    const before = store.getProposal(id);
    // Executing can take a while. The buttons go away now, so the owner sees the tap landed.
    if (decision === 'approve' && before?.status === 'pending') await showInDm(before, workingMessage(before));
    let applied = false;
    try {
      applied = await hooks.onDecision(id, decision, editedBody);
    } catch (err) {
      ctx.log('approvals: decision failed', { proposalId: id, decision, error: errorText(err) });
      // The owner tapped a button and would otherwise see nothing happen.
      await say(`Could not ${decision} proposal #${id}: ${errorText(err)}`);
    }
    // A tap on a proposal that was already decided, or a decision that failed: the DM must not keep
    // stale buttons or a "Working on it" that nothing will ever replace.
    if (!applied) await showCurrentState(id);
  }

  function isOwner(body: Record<string, unknown>, what: string): boolean {
    const userId = record(body.user)?.id;
    if (userId === ownerUserId) return true;
    ctx.log(`approvals: ignored ${what} from a user who is not the owner`, { userId });
    return false;
  }

  async function onBlockActions(body: Record<string, unknown>): Promise<void> {
    if (!isOwner(body, 'button click')) return;
    const action = record(Array.isArray(body.actions) ? body.actions[0] : null);
    const actionId = action?.action_id;
    if (actionId !== APPROVE_ACTION && actionId !== REJECT_ACTION && actionId !== EDIT_ACTION) return;
    const id = parseProposalId(action?.value);
    if (id === null) {
      ctx.log('approvals: ignored button with an invalid proposal id', { actionId });
      return;
    }
    if (actionId === APPROVE_ACTION) return decide(id, 'approve');
    if (actionId === REJECT_ACTION) return decide(id, 'reject');

    const proposal = store.getProposal(id);
    if (!proposal) {
      await say(`Proposal #${id} is no longer waiting for a decision.`);
      return;
    }
    if (proposal.status !== 'pending') {
      await showCurrentState(id);
      return;
    }
    const current = editableBody(proposal);
    if (current === null) {
      ctx.log('approvals: ignored edit for a proposal without text', { proposalId: id });
      return;
    }
    if (current.length > SLACK_TEXT_LIMIT) {
      // A Slack text input holds 3000 characters. Prefilling a cut copy would silently drop the rest on submit.
      await say(`Proposal #${id} is ${current.length} characters long, which is too long to edit in Slack. Approve it as it is, or reject it.`);
      return;
    }
    if (typeof body.trigger_id !== 'string') {
      ctx.log('approvals: edit click without a trigger_id', { proposalId: id });
      return;
    }
    await client.openView(body.trigger_id, editModal(id, current));
  }

  async function onViewSubmission(body: Record<string, unknown>, ack: Ack): Promise<void> {
    const view = record(body.view);
    if (view?.callback_id !== EDIT_CALLBACK || !isOwner(body, 'modal submission')) {
      await ack();
      return;
    }
    const id = parseProposalId(view.private_metadata);
    if (id === null) {
      await ack();
      ctx.log('approvals: ignored modal with an invalid proposal id');
      return;
    }
    const values = record(record(view.state)?.values);
    const value = record(record(values?.[EDIT_BLOCK])?.[EDIT_INPUT])?.value;
    const edited = typeof value === 'string' ? value.trim() : '';
    if (edited === '') {
      // For a modal, the validation error has to travel in the ack itself.
      await ack({ response_action: 'errors', errors: { [EDIT_BLOCK]: 'The text cannot be empty.' } });
      return;
    }
    await ack();
    await decide(id, 'approve', edited);
  }

  return {
    say,

    async requestApproval(proposal) {
      const message = approvalMessage(proposal);
      if (proposal.slackChannel && proposal.slackTs) {
        // Startup recovery asks again: the DM may show "Working on it" for a tap that never reached the store.
        await client.updateMessage(proposal.slackChannel, proposal.slackTs, message.text, message.blocks);
        return;
      }
      const ts = await client.postMessage(dmChannel, message.text, message.blocks);
      store.setProposalSlackMessage(proposal.id, dmChannel, ts);
    },

    async reportOutcome(proposal) {
      const message = outcomeMessage(proposal);
      if (proposal.slackChannel && proposal.slackTs) {
        try {
          await client.updateMessage(proposal.slackChannel, proposal.slackTs, message.text, message.blocks);
          return;
        } catch (err) {
          // The owner may have deleted the DM. The outcome still has to reach them.
          ctx.log('approvals: could not update the approval message, posting a new one', {
            proposalId: proposal.id,
            error: errorText(err),
          });
        }
      }
      await client.postMessage(dmChannel, message.text, message.blocks);
    },

    async handleInteractive(body, ack) {
      try {
        const payload = record(body);
        if (payload?.type === 'view_submission') {
          await onViewSubmission(payload, ack);
          return;
        }
        // Slack shows an error on the button unless the click is acknowledged within 3 seconds.
        await ack();
        if (payload?.type === 'block_actions') await onBlockActions(payload);
      } catch (err) {
        ctx.log('approvals: interactive handler failed', { error: errorText(err) });
      }
    },

    async handleMessage(event, ack) {
      try {
        await ack();
        const message = record(event);
        if (!message || message.channel_type !== 'im') return;
        // The bot's own posts and message edits arrive here too.
        if (message.subtype !== undefined || message.bot_id !== undefined) return;
        if (message.user !== ownerUserId || message.channel !== dmChannel) {
          ctx.log('approvals: ignored DM from a user who is not the owner', { userId: message.user });
          return;
        }
        const text = typeof message.text === 'string' ? decodeSlackText(message.text).trim() : '';
        const command = text.toLowerCase();
        if (command === 'pause' || command === 'resume' || command === 'status') {
          await say(await hooks.onCommand(command));
        } else if (text === '' || typeof message.ts !== 'string') {
          // A DM with only a file or an image has no text to act on.
          await say(HELP_TEXT);
        } else if (text.length > MAX_INSTRUCTION_CHARS) {
          await say(`That instruction is ${text.length} characters long. The limit is ${MAX_INSTRUCTION_CHARS}, so nothing was started. Send a shorter one.`);
        } else {
          // Everything above already established that the owner wrote this text, so it is an instruction.
          let reply: string;
          try {
            reply = await hooks.onInstruction(text, message.ts, dmChannel);
          } catch (err) {
            ctx.log('approvals: instruction failed', { error: errorText(err) });
            reply = `Could not take that instruction: ${errorText(err)}`;
          }
          await say(reply);
        }
      } catch (err) {
        ctx.log('approvals: message handler failed', { error: errorText(err) });
      }
    },
  };
}

function webSlackClient(web: WebClient): SlackClient {
  return {
    async postMessage(channel, text, blocks) {
      const res = await web.chat.postMessage(blocks ? { channel, text, blocks } : { channel, text });
      if (!res.ts) throw new Error('Slack chat.postMessage returned no ts');
      return res.ts;
    },
    async updateMessage(channel, ts, text, blocks) {
      await web.chat.update({ channel, ts, text, blocks });
    },
    async openView(triggerId, view) {
      await web.views.open({ trigger_id: triggerId, view });
    },
  };
}

export async function startNotifier(config: Config, store: Store, hooks: NotifierHooks): Promise<Notifier> {
  const web = new WebClient(config.slack.botToken);
  const opened = await web.conversations.open({ users: config.slack.ownerUserId });
  const dmChannel = opened.channel?.id;
  if (!dmChannel) throw new Error('Slack conversations.open returned no DM channel for the owner');

  const approvals = createApprovals({
    client: webSlackClient(web),
    store,
    hooks,
    ownerUserId: config.slack.ownerUserId,
    dmChannel,
    log,
  });

  const socket = new SocketModeClient({ appToken: config.slack.appToken });
  // The handlers catch their own errors, so these promises never reject.
  socket.on('interactive', ({ body, ack }: { body: unknown; ack: Ack }) => {
    void approvals.handleInteractive(body, ack);
  });
  socket.on('message', ({ event, ack }: { event: unknown; ack: Ack }) => {
    void approvals.handleMessage(event, ack);
  });
  // An EventEmitter throws when "error" has no listener, which would take the daemon down.
  socket.on('error', (err: unknown) => {
    log('approvals: socket mode error', { error: errorText(err) });
  });
  await socket.start();

  return {
    requestApproval: approvals.requestApproval,
    reportOutcome: approvals.reportOutcome,
    say: approvals.say,
    async stop() {
      await socket.disconnect();
    },
  };
}
