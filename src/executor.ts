import { WebClient } from '@slack/web-api';
import { escapeMrkdwn } from './approvals/blocks.ts';
import type { Deps, MrRef, NoteTarget, Proposal } from './types.ts';

export type SlackPoster = (message: { channel: string; thread_ts?: string; text: string }) => Promise<void>;

function ownerPoster(userToken: string): SlackPoster {
  // No automatic retries: a post whose response was lost must fail visibly, not be sent a second time.
  const web = new WebClient(userToken, { retryConfig: { retries: 0 } });
  return async (message) => {
    await web.chat.postMessage(message);
  };
}

function mrTarget(mr: MrRef): NoteTarget {
  return { projectId: mr.projectId, kind: 'merge_requests', iid: mr.iid };
}

// The owner can edit the text in Slack, so an empty body can reach this point.
function requireBody(body: string): string {
  if (body.trim() === '') throw new Error('refusing to post an empty message');
  return body;
}

const AI_FOOTER = '_[Drafted with AI assistant]_';

/**
 * GitLab runs a line that starts with a quick action ("/approve", "/merge", "/assign @x") as a command of the
 * author. A note posts words only, so the slash is escaped. Markdown renders "\/" as a plain slash.
 * Merge request descriptions run quick actions too, so they pass through here as well.
 */
export function withoutQuickActions(body: string): string {
  return body.replace(/^([ \t]*)\/(?=[a-z0-9_-]+(?:[ \t]|$))/gim, '$1\\/');
}

/**
 * Every GitLab comment standin posts has its quick actions neutralized and ends with the footer, exactly once.
 * Slack replies do not pass through here.
 */
function withFooter(body: string): string {
  const text = withoutQuickActions(body).trimEnd();
  return text.endsWith(AI_FOOTER) ? text : `${text}\n\n${AI_FOOTER}`;
}

/**
 * Performs the approved action and returns a short result text.
 * State is re-read right before acting, because a proposal can wait for hours.
 * `postSlack` exists so tests do not reach Slack.
 */
export async function execute(proposal: Proposal, deps: Deps, postSlack?: SlackPoster): Promise<string> {
  const { gitlab, repos, config, log } = deps;

  switch (proposal.kind) {
    case 'mr_push_fix': {
      const { mr, worktree, commitSha, baseSha } = proposal.payload;
      try {
        const fresh = await gitlab.getMr(mr.projectId, mr.iid);
        if (!fresh.open) throw new Error('merge request is no longer open');
        if (fresh.headSha !== baseSha) throw new Error('branch moved since the fix was prepared');
        if (fresh.fromFork) throw new Error('source branch lives in a fork, standin never pushes to forks');
        await repos.push(worktree, fresh, commitSha, baseSha);
        return `Pushed ${commitSha.slice(0, 8)} to ${fresh.sourceBranch}`;
      } finally {
        await repos.remove(worktree);
      }
    }

    case 'mr_approve': {
      const { mr, sha } = proposal.payload;
      const fresh = await gitlab.getMr(mr.projectId, mr.iid);
      if (!fresh.open) throw new Error('merge request is no longer open');
      if (fresh.headSha !== sha) throw new Error('new commits since the review');
      // The review diffed against mr.targetBranch. A retarget keeps the head sha but changes what the approval covers.
      if (fresh.targetBranch !== mr.targetBranch) throw new Error('target branch changed since the review');
      await gitlab.approve(fresh, sha);
      return `Approved !${fresh.iid} at ${sha.slice(0, 8)}`;
    }

    case 'mr_review_comments': {
      const { mr, body } = proposal.payload;
      await gitlab.createNote(mrTarget(mr), withFooter(requireBody(body)));
      return `Posted review comments on !${mr.iid}`;
    }

    case 'gitlab_note': {
      const { target, discussionId, todoId } = proposal.payload;
      const body = withFooter(requireBody(proposal.payload.body));
      if (discussionId !== null) await gitlab.replyToThread(target, discussionId, body);
      else await gitlab.createNote(target, body);
      if (todoId !== null) {
        // The comment is already posted. A todo that stays open must not report the action as failed.
        try {
          await gitlab.markTodoDone(todoId);
        } catch (err) {
          log('could not mark todo done', { todoId, error: err instanceof Error ? err.message : String(err) });
        }
      }
      return discussionId !== null ? 'Replied in the thread' : 'Posted the comment';
    }

    case 'slack_reply': {
      const { channelId, threadTs } = proposal.payload;
      const post = postSlack ?? ownerPoster(config.slack.userToken);
      // The draft comes from an agent that read untrusted Slack text, or from the owner's plain text edit.
      // Escaped, it cannot produce <!channel>, <@U...> or disguised links in the owner's name.
      const text = escapeMrkdwn(requireBody(proposal.payload.body));
      // Without thread_ts Slack posts a new top-level message. An empty or null value must not be sent at all.
      await post(threadTs === null ? { channel: channelId, text } : { channel: channelId, thread_ts: threadTs, text });
      return threadTs === null ? 'Posted in Slack' : 'Replied in Slack';
    }

    case 'mr_open': {
      const { projectId, sshUrl, sourceBranch, targetBranch, worktree, commitSha } = proposal.payload;
      try {
        if (commitSha !== null) {
          if (worktree === null) throw new Error('the prepared commit has no worktree');
          // The target branch is the default branch the commit was built on. pushNewBranch refuses to push to it,
          // and it can only create the source branch, never move an existing one.
          await repos.pushNewBranch(worktree, sshUrl, commitSha, sourceBranch, targetBranch);
        }
        let url: string;
        try {
          url = await gitlab.createMr(projectId, {
            sourceBranch,
            targetBranch,
            title: proposal.payload.title,
            description: withoutQuickActions(proposal.payload.description),
          });
        } catch (err) {
          if (commitSha === null) throw err;
          // The owner has to know that a branch now exists on GitLab without a merge request.
          throw new Error(`pushed ${sourceBranch} but could not open the merge request: ${err instanceof Error ? err.message : String(err)}`);
        }
        return `Opened ${url}`;
      } finally {
        if (worktree !== null) await repos.remove(worktree);
      }
    }
  }
}

/** Removes the worktree of a rejected or failed fix or new merge request. Other kinds hold nothing on disk. */
export async function discard(proposal: Proposal, deps: Deps): Promise<void> {
  if (proposal.kind === 'mr_push_fix') await deps.repos.remove(proposal.payload.worktree);
  if (proposal.kind === 'mr_open' && proposal.payload.worktree !== null) await deps.repos.remove(proposal.payload.worktree);
}
