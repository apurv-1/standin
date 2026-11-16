import type { Config, Deps, FailedJob, FeedbackThread, Gitlab, GitlabTodo, MrRef, NoteTarget, ThreadNote } from './types.ts';

const PER_PAGE = 100;
// 20 pages of 100 is far more than one person's open MRs or one MR's discussions.
// The cap only exists so a misbehaving server cannot keep the poll looping.
const MAX_PAGES = 20;
const REQUEST_TIMEOUT_MS = 30_000;
const MAX_FAILED_JOBS = 5;
const LOG_TAIL_LINES = 150;
const LOG_TAIL_CHARS = 12_000;
const MENTION_ACTIONS = ['mentioned', 'directly_addressed'];

type Json = Record<string, unknown>;

interface RequestOptions {
  query?: Record<string, string>;
  body?: Json;
  /** Return the raw response text instead of parsed JSON. Job traces are plain text. */
  text?: boolean;
}

// GitLab responses are untrusted input. These helpers fail loudly on an unexpected shape
// instead of letting undefined flow into dedupe keys, prompts, and git commands.
function asObject(value: unknown, what: string): Json {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new Error(`GitLab response: expected ${what} to be an object`);
  }
  return value as Json;
}

function asArray(value: unknown, what: string): unknown[] {
  if (!Array.isArray(value)) throw new Error(`GitLab response: expected ${what} to be an array`);
  return value;
}

function asString(value: unknown, what: string): string {
  if (typeof value !== 'string') throw new Error(`GitLab response: expected ${what} to be a string`);
  return value;
}

function asInt(value: unknown, what: string): number {
  if (typeof value !== 'number' || !Number.isInteger(value)) {
    throw new Error(`GitLab response: expected ${what} to be an integer`);
  }
  return value;
}

function username(user: unknown, what: string): string {
  return asString(asObject(user, what).username, `${what}.username`);
}

/** A non-2xx answer. The status lets a caller tell a permanent answer from a transient one. */
class GitlabHttpError extends Error {
  status: number;

  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function tail(log: string): string {
  const lines = log.split('\n').slice(-LOG_TAIL_LINES).join('\n');
  return lines.length > LOG_TAIL_CHARS ? lines.slice(-LOG_TAIL_CHARS) : lines;
}

export function createGitlab(config: Config, log: Deps['log'] = () => {}): Gitlab {
  const base = `https://${config.gitlab.host}/api/v4`;
  const token = config.gitlab.token;
  let cachedMe: string | null = null;
  const sshUrls = new Map<number, string>();

  async function request(method: string, path: string, options: RequestOptions = {}): Promise<{ data: unknown; nextPage: string }> {
    const query = options.query ? `?${new URLSearchParams(options.query).toString()}` : '';
    const headers: Record<string, string> = { 'PRIVATE-TOKEN': token };
    if (options.body) headers['Content-Type'] = 'application/json';
    const response = await fetch(`${base}${path}${query}`, {
      method,
      headers,
      body: options.body ? JSON.stringify(options.body) : undefined,
      signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS),
    });
    const text = await response.text();
    if (!response.ok) {
      // The body is shown to the owner and to logs, so strip the token in case a proxy echoes it.
      const excerpt = (token ? text.replaceAll(token, '[redacted]') : text).replace(/\s+/g, ' ').trim().slice(0, 200);
      throw new GitlabHttpError(`GitLab ${method} ${path} failed with ${response.status}: ${excerpt}`, response.status);
    }
    const nextPage = response.headers.get('x-next-page') ?? '';
    if (options.text) return { data: text, nextPage };
    if (text === '') return { data: null, nextPage };
    try {
      return { data: JSON.parse(text), nextPage };
    } catch {
      throw new Error(`GitLab ${method} ${path} returned a body that is not JSON`);
    }
  }

  async function get(path: string, query?: Record<string, string>): Promise<unknown> {
    return (await request('GET', path, { query })).data;
  }

  async function getAll(path: string, query: Record<string, string> = {}): Promise<unknown[]> {
    const items: unknown[] = [];
    let page = '1';
    for (let i = 0; i < MAX_PAGES; i++) {
      const { data, nextPage } = await request('GET', path, { query: { ...query, per_page: String(PER_PAGE), page } });
      items.push(...asArray(data, path));
      if (nextPage === '') break;
      page = nextPage;
    }
    return items;
  }

  async function me(): Promise<string> {
    if (cachedMe === null) cachedMe = username(await get('/user'), 'user');
    return cachedMe;
  }

  async function sshUrl(projectId: number): Promise<string> {
    const cached = sshUrls.get(projectId);
    if (cached !== undefined) return cached;
    const project = asObject(await get(`/projects/${projectId}`), 'project');
    const url = asString(project.ssh_url_to_repo, 'project.ssh_url_to_repo');
    sshUrls.set(projectId, url);
    return url;
  }

  async function toMrRef(raw: unknown): Promise<MrRef> {
    const mr = asObject(raw, 'merge request');
    const projectId = asInt(mr.project_id, 'merge_request.project_id');
    const iid = asInt(mr.iid, 'merge_request.iid');
    const fullRef = asString(asObject(mr.references, 'merge_request.references').full, 'merge_request.references.full');
    // source_project_id is null when the fork was deleted. That still counts as a fork:
    // there is no branch standin could push to.
    const fromFork = mr.source_project_id !== projectId;
    return {
      projectId,
      projectPath: fullRef.replace(/!\d+$/, ''),
      iid,
      title: asString(mr.title, 'merge_request.title'),
      webUrl: asString(mr.web_url, 'merge_request.web_url'),
      sourceBranch: asString(mr.source_branch, 'merge_request.source_branch'),
      targetBranch: asString(mr.target_branch, 'merge_request.target_branch'),
      headSha: asString(mr.sha, 'merge_request.sha'),
      open: mr.state === 'opened',
      author: username(mr.author, 'merge_request.author'),
      // Always the target project. It serves the head of every MR, fork or not, and the owner
      // can read it, which is not true for a private fork.
      sshUrl: await sshUrl(projectId),
      fromFork,
    };
  }

  async function listMrs(query: Record<string, string>): Promise<MrRef[]> {
    const raw = await getAll('/merge_requests', { ...query, state: 'opened' });
    const refs: MrRef[] = [];
    for (const item of raw) {
      try {
        // An MR without commits has a null sha. There is nothing to review or fix on it yet.
        if (typeof asObject(item, 'merge request').sha !== 'string') continue;
        refs.push(await toMrRef(item));
      } catch (error) {
        // One unreadable MR must not hide every other MR from the poll.
        log('gitlab: skipping merge request', { error: errorText(error) });
      }
    }
    return refs;
  }

  function mrPath(projectId: number, iid: number): string {
    return `/projects/${projectId}/merge_requests/${iid}`;
  }

  async function approvedByMe(mr: MrRef): Promise<boolean> {
    const owner = await me();
    const approvals = asObject(await get(`${mrPath(mr.projectId, mr.iid)}/approvals`), 'approvals');
    return asArray(approvals.approved_by ?? [], 'approvals.approved_by').some(
      (entry) => username(asObject(entry, 'approvals.approved_by[]').user, 'approvals.approved_by[].user') === owner,
    );
  }

  function toThreadNote(raw: Json): ThreadNote {
    const position = typeof raw.position === 'object' && raw.position !== null ? (raw.position as Json) : null;
    return {
      id: asInt(raw.id, 'note.id'),
      author: username(raw.author, 'note.author'),
      body: asString(raw.body, 'note.body'),
      file: position !== null && typeof position.new_path === 'string' ? position.new_path : null,
      line: position !== null && typeof position.new_line === 'number' ? position.new_line : null,
    };
  }

  async function jobLogTail(projectId: number, jobId: number): Promise<string> {
    try {
      const { data } = await request('GET', `/projects/${projectId}/jobs/${jobId}/trace`, { text: true });
      return tail(data as string);
    } catch (error) {
      // GitLab answers 404 for a job that never wrote a log and 403 for a log the token may not read.
      // Neither changes on a retry, so the job is reported without a log instead of blocking the event.
      if (error instanceof GitlabHttpError && (error.status === 404 || error.status === 403)) return '(no log available)';
      throw error;
    }
  }

  function notesPath(target: NoteTarget): string {
    return `/projects/${target.projectId}/${target.kind}/${target.iid}`;
  }

  return {
    me,

    async listReviewMrs() {
      const mrs = await listMrs({ scope: 'all', reviewer_username: await me(), wip: 'no' });
      const pending: MrRef[] = [];
      for (const mr of mrs) {
        try {
          if (!(await approvedByMe(mr))) pending.push(mr);
        } catch (error) {
          // An approvals error says nothing about whether the owner already approved, so the MR waits for the next poll.
          log(`gitlab: skipping ${mr.projectPath}!${mr.iid}`, { error: errorText(error) });
        }
      }
      return pending;
    },

    listMyMrs() {
      return listMrs({ scope: 'created_by_me' });
    },

    async getMr(projectId, iid) {
      return toMrRef(await get(mrPath(projectId, iid)));
    },

    async listUnresolvedThreads(mr) {
      const discussions = await getAll(`${mrPath(mr.projectId, mr.iid)}/discussions`);
      const threads: FeedbackThread[] = [];
      for (const item of discussions) {
        const discussion = asObject(item, 'discussion');
        const notes = asArray(discussion.notes, 'discussion.notes').map((note) => asObject(note, 'note'));
        if (!notes.some((note) => note.resolvable === true && note.resolved !== true)) continue;
        threads.push({
          discussionId: asString(discussion.id, 'discussion.id'),
          notes: notes.filter((note) => note.system !== true).map(toThreadNote),
        });
      }
      return threads;
    },

    async failedPipeline(mr) {
      const detail = asObject(await get(mrPath(mr.projectId, mr.iid)), 'merge request');
      if (typeof detail.head_pipeline !== 'object' || detail.head_pipeline === null) return null;
      const pipeline = detail.head_pipeline as Json;
      // head_pipeline belongs to the MR's current head. Its own sha is a temporary merge commit for
      // merged results and merge train pipelines, so staleness is checked on the MR sha instead.
      if (pipeline.status !== 'failed' || detail.sha !== mr.headSha) return null;
      return {
        id: asInt(pipeline.id, 'head_pipeline.id'),
        webUrl: asString(pipeline.web_url, 'head_pipeline.web_url'),
      };
    },

    async failedJobs(mr, pipelineId) {
      const failed = await getAll(`/projects/${mr.projectId}/pipelines/${pipelineId}/jobs`, { 'scope[]': 'failed' });
      const jobs: FailedJob[] = [];
      // A failed job with allow_failure does not fail the pipeline, so it is not something to fix.
      const blocking = failed.map((item) => asObject(item, 'job')).filter((job) => job.allow_failure !== true);
      for (const job of blocking.slice(0, MAX_FAILED_JOBS)) {
        const jobId = asInt(job.id, 'job.id');
        jobs.push({
          id: jobId,
          name: asString(job.name, 'job.name'),
          stage: asString(job.stage, 'job.stage'),
          webUrl: asString(job.web_url, 'job.web_url'),
          logTail: await jobLogTail(mr.projectId, jobId),
        });
      }
      return jobs;
    },

    async listMentionTodos() {
      const todos: GitlabTodo[] = [];
      for (const item of await getAll('/todos', { state: 'pending' })) {
        const todo = asObject(item, 'todo');
        const action = todo.action_name;
        const targetType = todo.target_type;
        if (typeof action !== 'string' || !MENTION_ACTIONS.includes(action)) continue;
        if (targetType !== 'MergeRequest' && targetType !== 'Issue') continue;
        const project = asObject(todo.project, 'todo.project');
        const target = asObject(todo.target, 'todo.target');
        todos.push({
          id: asInt(todo.id, 'todo.id'),
          action,
          targetType,
          projectId: asInt(project.id, 'todo.project.id'),
          projectPath: asString(project.path_with_namespace, 'todo.project.path_with_namespace'),
          iid: asInt(target.iid, 'todo.target.iid'),
          targetTitle: asString(target.title, 'todo.target.title'),
          targetUrl: asString(todo.target_url, 'todo.target_url'),
          author: username(todo.author, 'todo.author'),
          body: asString(todo.body, 'todo.body'),
        });
      }
      return todos;
    },

    async markTodoDone(todoId) {
      await request('POST', `/todos/${todoId}/mark_as_done`);
    },

    async approve(mr, sha) {
      await request('POST', `${mrPath(mr.projectId, mr.iid)}/approve`, { body: { sha } });
    },

    async createNote(target, body) {
      await request('POST', `${notesPath(target)}/notes`, { body: { body } });
    },

    async replyToThread(target, discussionId, body) {
      await request('POST', `${notesPath(target)}/discussions/${encodeURIComponent(discussionId)}/notes`, { body: { body } });
    },

    async getProject(path) {
      const project = asObject(await get(`/projects/${encodeURIComponent(path)}`), 'project');
      return {
        id: asInt(project.id, 'project.id'),
        path: asString(project.path_with_namespace, 'project.path_with_namespace'),
        sshUrl: asString(project.ssh_url_to_repo, 'project.ssh_url_to_repo'),
        // GitLab sends null for a repository without commits. That fails here, and there is nothing to branch from anyway.
        defaultBranch: asString(project.default_branch, 'project.default_branch'),
      };
    },

    async branchExists(projectId, branch) {
      try {
        await get(`/projects/${projectId}/repository/branches/${encodeURIComponent(branch)}`);
        return true;
      } catch (error) {
        if (error instanceof GitlabHttpError && error.status === 404) return false;
        throw error;
      }
    },

    async createMr(projectId, mr) {
      const { data } = await request('POST', `/projects/${projectId}/merge_requests`, {
        body: {
          source_branch: mr.sourceBranch,
          target_branch: mr.targetBranch,
          title: mr.title,
          description: mr.description,
          remove_source_branch: true,
        },
      });
      return asString(asObject(data, 'merge request').web_url, 'merge_request.web_url');
    },
  };
}
