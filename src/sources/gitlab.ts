import type { Deps, EventKind, EventPayloads, MrRef } from '../types.ts';

/** Set once the first poll has recorded everything that already existed. */
const BASELINE_KEY = 'gitlab_baseline';

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export async function pollGitlab(deps: Deps): Promise<number> {
  const { config, store, gitlab, log } = deps;
  const owner = await gitlab.me();
  let inserted = 0;
  // The first poll records what is already open (old todos, review requests, threads, failed pipelines) as skipped,
  // so standin only works on what happens after it starts. Without this, the first run works through months of backlog.
  const firstPoll = store.getCursor(BASELINE_KEY) === null;
  let complete = true;

  function add<K extends EventKind>(kind: K, dedupeKey: string, payload: EventPayloads[K]): void {
    if (store.insertEvent(kind, dedupeKey, payload, firstPoll ? 'skipped' : 'new') && !firstPoll) inserted++;
  }

  const allowed = (projectPath: string): boolean =>
    config.projects.length === 0 || config.projects.some((prefix) => projectPath.startsWith(prefix));

  // One broken MR or one failing list call must not hide everything else from the owner,
  // so each step runs in its own guard and the poll carries on.
  async function guarded(what: string, step: () => Promise<void>): Promise<void> {
    try {
      await step();
    } catch (error) {
      complete = false;
      log(`gitlab poll: ${what} failed`, { error: errorText(error) });
    }
  }

  const ref = (mr: MrRef): string => `${mr.projectPath}!${mr.iid}`;

  await guarded('listing review MRs', async () => {
    for (const mr of await gitlab.listReviewMrs()) {
      if (!allowed(mr.projectPath) || mr.author === owner) continue;
      add('review_requested', `review:${ref(mr)}@${mr.headSha}`, { mr });
    }
  });

  await guarded('listing own MRs', async () => {
    for (const mr of await gitlab.listMyMrs()) {
      if (!allowed(mr.projectPath)) continue;

      await guarded(`feedback check for ${ref(mr)}`, async () => {
        // The highest note id already handed to a fix run for this MR. GitLab note ids only grow.
        const seenKey = `feedback_seen:${ref(mr)}`;
        const seen = Number(store.getCursor(seenKey) ?? 0);
        // A thread whose last note is the owner's is waiting on the reviewer, not on the owner.
        // A thread whose last note was already handed to a fix run is waiting on the owner's decision in Slack.
        const threads = (await gitlab.listUnresolvedThreads(mr)).filter((thread) => {
          const last = thread.notes.at(-1);
          return last !== undefined && last.author !== owner && last.id > seen;
        });
        if (threads.length === 0) return;
        const highestNoteId = Math.max(...threads.flatMap((thread) => thread.notes.map((note) => note.id)));
        add('mr_feedback', `feedback:${ref(mr)}:${highestNoteId}`, { mr, threads });
        // Also set when the event already existed, so a database from before the cursor catches up without a second run.
        store.setCursor(seenKey, String(highestNoteId));
      });

      await guarded(`pipeline check for ${ref(mr)}`, async () => {
        // The fix handler never pushes to a fork, and a fork MR's pipeline lives in the fork project.
        if (mr.fromFork) return;
        const pipeline = await gitlab.failedPipeline(mr);
        if (pipeline === null) return;
        const key = `pipeline:${ref(mr)}:${pipeline.id}`;
        // Job traces are large downloads. A pipeline that already has its event needs none of them.
        if (store.hasEvent(key)) return;
        if (firstPoll) {
          add('mr_pipeline_failed', key, { mr, pipelineId: pipeline.id, pipelineUrl: pipeline.webUrl, jobs: [] });
          return;
        }
        const jobs = await gitlab.failedJobs(mr, pipeline.id);
        // A pipeline that failed without a failed job of its own (a trigger job, a config error) gives the fix nothing to read.
        if (jobs.length === 0) return;
        const payload = { mr, pipelineId: pipeline.id, pipelineUrl: pipeline.webUrl, jobs };
        add('mr_pipeline_failed', key, payload);
      });
    }
  });

  await guarded('listing mention todos', async () => {
    for (const todo of await gitlab.listMentionTodos()) {
      if (!allowed(todo.projectPath) || todo.author === owner) continue;
      add('gitlab_mention', `todo:${todo.id}`, { todo });
    }
  });

  // A failed step may have hidden old items, so the baseline is taken again on the next poll.
  if (firstPoll && complete) {
    store.setCursor(BASELINE_KEY, new Date().toISOString());
    log('gitlab poll: recorded existing items as the starting point; only newer ones will be handled');
  }

  return inserted;
}
