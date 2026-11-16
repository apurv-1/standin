import { spawn } from 'node:child_process';
import type { AgentRequest, Config, RunAgent, Store } from './types.ts';

const DEFAULT_TIMEOUT_MS = 15 * 60 * 1000;
// A stuck child gets this long to exit after SIGTERM before it is killed outright.
const KILL_GRACE_MS = 5000;
// A result object is a few KB. This only stops a runaway child from filling memory.
const MAX_OUTPUT_BYTES = 20 * 1024 * 1024;

// In headless mode the Slack connector is the account-level one, not the plugin.
const SLACK_TOOL_PREFIX = 'mcp__claude_ai_Slack__';

// Nothing outside this allow list can run in -p mode, so there is no deny list for the write tools.
export const SLACK_READ_TOOLS: readonly string[] = [
  'slack_search_public_and_private',
  'slack_search_public',
  'slack_read_thread',
  'slack_read_channel',
  // Read-only lookups: an instruction names a channel or a person, and these turn the name into an id.
  'slack_search_channels',
  'slack_search_users',
].map((tool) => SLACK_TOOL_PREFIX + tool);

/**
 * Every "slack-read" prompt begins with this. The connector's tools are deferred, so the model
 * cannot call them until ToolSearch has loaded them. The schema of such a run has a "toolError" string.
 */
export const SLACK_READ_PREAMBLE = [
  'Before anything else, call the ToolSearch tool with the query "slack search". That loads the Slack tools.',
  'If the Slack tools do not load or a Slack call fails, do not guess and do not answer from memory: set "toolError" in the structured output to one sentence that says what failed, and leave the other fields empty.',
  'Leave "toolError" empty when the Slack tools worked.',
].join('\n');

export class AgentBudgetError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'AgentBudgetError';
  }
}

/** The daemon is shutting down and killed the run. The event stays "processing" for startup recovery. */
export class AgentAbortedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'AgentAbortedError';
  }
}

function accessArgs(access: AgentRequest['access']): string[] {
  switch (access) {
    case 'none':
      return ['--restricted', '--strict-mcp-config', '--tools', ''];
    case 'read':
      return ['--restricted', '--strict-mcp-config', '--tools', 'Read,Grep,Glob'];
    case 'edit':
      return [
        '--restricted',
        '--strict-mcp-config',
        '--tools',
        'Read,Grep,Glob,Edit,Write',
        '--permission-mode',
        'acceptEdits',
      ];
    case 'slack-read':
      // The Slack connector comes from the claude.ai account, so no --restricted and no --strict-mcp-config.
      // An empty --setting-sources keeps the owner's settings, plugins, and hooks out of the run.
      // ToolSearch is the only built-in tool: it loads the deferred Slack tools.
      return ['--setting-sources', '', '--tools', 'ToolSearch', '--allowedTools', SLACK_READ_TOOLS.join(',')];
  }
}

/** Arguments for the claude CLI. The prompt is not here: it goes in on stdin. */
export function buildArgs(req: AgentRequest, config: Config): string[] {
  return [
    '-p',
    '--model',
    req.model,
    '--output-format',
    'json',
    '--json-schema',
    JSON.stringify(req.schema),
    '--no-session-persistence',
    '--max-budget-usd',
    String(config.limits.runBudgetUsd),
    ...accessArgs(req.access),
  ];
}

interface ChildResult {
  code: number | null;
  stdout: string;
  stderr: string;
  timedOut: boolean;
  aborted: boolean;
}

/** Runs the child to completion, timeout, or abort. Rejects only when the process could not be started. */
function runChild(
  bin: string,
  args: string[],
  cwd: string,
  prompt: string,
  timeoutMs: number,
  signal: AbortSignal | undefined,
): Promise<ChildResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, args, { cwd, stdio: ['pipe', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    let settled = false;
    let killTimer: NodeJS.Timeout | undefined;

    function kill(why: 'timedOut' | 'aborted'): void {
      if (settled) return;
      child.kill('SIGTERM');
      killTimer = setTimeout(() => child.kill('SIGKILL'), KILL_GRACE_MS);
      killTimer.unref();
      // Do not wait for "close": a grandchild that keeps the pipes open would hang the daemon.
      settle(() => resolve({ code: null, stdout, stderr, timedOut: why === 'timedOut', aborted: why === 'aborted' }));
    }

    const timer = setTimeout(() => kill('timedOut'), timeoutMs);
    const onAbort = (): void => kill('aborted');
    signal?.addEventListener('abort', onAbort, { once: true });

    function settle(finish: () => void): void {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      finish();
    }

    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    child.stdout.on('data', (chunk: string) => {
      if (stdout.length < MAX_OUTPUT_BYTES) stdout += chunk;
    });
    child.stderr.on('data', (chunk: string) => {
      if (stderr.length < MAX_OUTPUT_BYTES) stderr += chunk;
    });
    child.on('exit', () => clearTimeout(killTimer));
    child.on('error', (err) => settle(() => reject(err)));
    child.on('close', (code) => settle(() => resolve({ code, stdout, stderr, timedOut: false, aborted: false })));

    // A child that exits before reading its input must not crash the daemon with EPIPE.
    child.stdin.on('error', () => {});
    child.stdin.end(prompt);
  });
}

function parseResult(stdout: string): Record<string, unknown> | null {
  try {
    const value: unknown = JSON.parse(stdout);
    if (typeof value === 'object' && value !== null && !Array.isArray(value)) {
      return value as Record<string, unknown>;
    }
  } catch {
    // Reported by the caller, together with the exit code.
  }
  return null;
}

function tail(text: string): string {
  return text.trim().slice(-500);
}

/** `options.signal` kills the running child when it aborts. The daemon aborts it on shutdown. */
export function createRunAgent(config: Config, store: Store, options: { signal?: AbortSignal } = {}): RunAgent {
  const { signal } = options;
  return async <T>(req: AgentRequest): Promise<T> => {
    if (signal?.aborted) throw new AgentAbortedError(`claude run "${req.label}" was not started: standin is stopping.`);
    const used = store.agentRunsLastDay();
    if (used >= config.limits.agentRunsPerDay) {
      throw new AgentBudgetError(
        `Daily agent run cap reached: ${used} of ${config.limits.agentRunsPerDay} runs in the last 24 hours.`,
      );
    }

    const bin = process.env.STANDIN_CLAUDE_BIN || 'claude';
    const name = `claude run "${req.label}"`;
    let out: ChildResult;
    try {
      out = await runChild(bin, buildArgs(req, config), req.cwd, req.prompt, req.timeoutMs ?? DEFAULT_TIMEOUT_MS, signal);
    } catch (err) {
      throw new Error(`${name} could not start: ${err instanceof Error ? err.message : String(err)}`);
    }

    const parsed = parseResult(out.stdout);
    const cost = parsed?.total_cost_usd;
    // Failed and timed out runs still count toward the daily cap. Their cost may be unknown.
    store.recordAgentRun(req.label, typeof cost === 'number' && Number.isFinite(cost) ? cost : 0);

    if (out.aborted) throw new AgentAbortedError(`${name} was killed: standin is stopping.`);
    if (out.timedOut) throw new Error(`${name} timed out and was killed.`);
    const result = typeof parsed?.result === 'string' ? parsed.result : '';
    if (out.code !== 0) {
      throw new Error(`${name} exited with code ${out.code}: ${tail(result || out.stderr || out.stdout)}`);
    }
    if (!parsed) throw new Error(`${name} printed output that is not a JSON object: ${tail(out.stdout)}`);
    if (parsed.is_error === true) {
      throw new Error(`${name} reported an error (${String(parsed.terminal_reason)}): ${tail(result)}`);
    }
    if (parsed.structured_output === undefined || parsed.structured_output === null) {
      throw new Error(`${name} returned no structured output: ${tail(result)}`);
    }
    return parsed.structured_output as T;
  };
}
