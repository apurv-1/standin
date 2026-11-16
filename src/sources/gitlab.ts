import type { Deps, MrRef } from '../types.ts';

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export async function pollGitlab(deps: Deps): Promise<number> {
  const { config, store, gitlab, log } = deps;
  const owner = await gitlab.me();
  let inserted = 0;

  const allowed = (projectPath: string): boolean =>
    config.projects.length === 0 || config.projects.some((prefix) => projectPath.startsWith(prefix));

  // One broken MR or one failing list call must not hide everything else from the owner,
  // so each step runs in its own guard and the poll carries on.
  async function guarded(what: string, step: () => Promise<void>): Promise<void> {
    try {
      await step();
    } catch (error) {
      log(`gitlab poll: ${what} failed`, { error: errorText(error) });
    }
  }

  const ref = (mr: MrRef): string => `${mr.projectPath}!${mr.iid}`;

  await guarded('listing review MRs', async () => {
    for (const mr of await gitlab.listReviewMrs()) {
      if (!allowed(mr.projectPath) || mr.author === owner) continue;
      if (store.insertEvent('review_requested', `review:${ref(mr)}@${mr.headSha}`, { mr })) inserted++;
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
        if (store.insertEvent('mr_feedback', `feedback:${ref(mr)}:${highestNoteId}`, { mr, threads })) inserted++;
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
        const jobs = await gitlab.failedJobs(mr, pipeline.id);
        // A pipeline that failed without a failed job of its own (a trigger job, a config error) gives the fix nothing to read.
        if (jobs.length === 0) return;
        const payload = { mr, pipelineId: pipeline.id, pipelineUrl: pipeline.webUrl, jobs };
        if (store.insertEvent('mr_pipeline_failed', key, payload)) inserted++;
      });
    }
  });

  await guarded('listing mention todos', async () => {
    for (const todo of await gitlab.listMentionTodos()) {
      if (!allowed(todo.projectPath) || todo.author === owner) continue;
      if (store.insertEvent('gitlab_mention', `todo:${todo.id}`, { todo })) inserted++;
    }
  });

  return inserted;
}
