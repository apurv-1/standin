import { execFileSync } from 'node:child_process';
import { readFileSync, statSync } from 'node:fs';
import { homedir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { log } from './log.ts';
import type { ActionKind, Config, Policy } from './types.ts';

/** Seams for tests. Production callers pass nothing. */
export interface LoadConfigOptions {
  env?: NodeJS.ProcessEnv;
  /** Returns the token glab holds for the host, or throws. */
  glabToken?: (host: string) => string;
}

type Raw = Record<string, unknown>;

const DEFAULT_POLICY: Record<ActionKind, Policy> = {
  mr_push_fix: 'auto',
  mr_approve: 'auto',
  mr_review_comments: 'ask',
  gitlab_note: 'ask',
  slack_reply: 'ask',
  mr_open: 'ask',
};

const SECTIONS = {
  gitlab: ['host'],
  slack: ['ownerUserId', 'groupIds'],
  policy: Object.keys(DEFAULT_POLICY),
  poll: ['gitlabSeconds', 'slackSeconds'],
  limits: ['agentRunsPerDay', 'fixAttemptsPerMr', 'runBudgetUsd'],
  models: ['triage', 'work'],
  git: ['signingKey'],
} as const;

const TOP_LEVEL_KEYS = [...Object.keys(SECTIONS), 'projects', 'stateDir', 'workDir'];

function isRecord(value: unknown): value is Raw {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function homeDir(env: NodeJS.ProcessEnv): string {
  return env.HOME || homedir();
}

function expandTilde(path: string, env: NodeJS.ProcessEnv): string {
  if (path === '~') return homeDir(env);
  if (path.startsWith('~/')) return join(homeDir(env), path.slice(2));
  return path;
}

/** The standin checkout, so config.json and .env live next to the code that reads them. */
const REPO_DIR = fileURLToPath(new URL('..', import.meta.url));

export function configDir(env: NodeJS.ProcessEnv = process.env): string {
  return env.STANDIN_CONFIG_DIR || REPO_DIR;
}

/** Returns the file text, or null when the file does not exist. Other read errors are thrown. */
function readOptional(path: string): string | null {
  try {
    return readFileSync(path, 'utf8');
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw error;
  }
}

function parseEnvFile(text: string): Record<string, string> {
  const values: Record<string, string> = {};
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (line === '' || line.startsWith('#')) continue;
    const match = /^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$/.exec(line);
    const key = match?.[1];
    if (key === undefined) continue;
    let value = match?.[2] ?? '';
    const quote = value[0];
    if (value.length >= 2 && (quote === '"' || quote === "'") && value.endsWith(quote)) {
      value = value.slice(1, -1);
    }
    values[key] = value;
  }
  return values;
}

function defaultGlabToken(host: string): string {
  return execFileSync('glab', ['config', 'get', 'token', '--host', host], {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'ignore'],
    timeout: 10_000,
  });
}

function nonEmptyString(value: unknown): string | undefined {
  return typeof value === 'string' && value.trim() !== '' ? value.trim() : undefined;
}

function wholeNumber(min: number): (value: unknown) => number | undefined {
  return (value) => (typeof value === 'number' && Number.isInteger(value) && value >= min ? value : undefined);
}

function positiveNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : undefined;
}

/**
 * Reads <configDir>/config.json and the secrets, and returns a fully validated Config.
 * Throws one Error that lists every problem, so the owner fixes the setup in one pass.
 */
export function loadConfig(options: LoadConfigOptions = {}): Config {
  const env = options.env ?? process.env;
  const glabToken = options.glabToken ?? defaultGlabToken;
  const dir = configDir(env);
  const configPath = join(dir, 'config.json');
  const envPath = join(dir, '.env');
  const problems: string[] = [];

  let root: Raw = {};
  try {
    const text = readOptional(configPath);
    if (text === null) {
      problems.push(`${configPath} does not exist (copy config.example.json there)`);
    } else {
      const parsed: unknown = JSON.parse(text);
      if (isRecord(parsed)) root = parsed;
      else problems.push(`${configPath} must contain a JSON object`);
    }
  } catch (error) {
    problems.push(`${configPath} could not be read: ${(error as Error).message}`);
  }

  // A typo such as "polcy" would otherwise silently fall back to defaults, some of which are "auto".
  for (const key of Object.keys(root)) {
    if (!TOP_LEVEL_KEYS.includes(key)) problems.push(`${key} is not a known setting`);
  }

  const section = (name: keyof typeof SECTIONS): Raw => {
    const value = root[name];
    if (value === undefined) return {};
    if (!isRecord(value)) {
      problems.push(`${name} must be an object`);
      return {};
    }
    const known: readonly string[] = SECTIONS[name];
    for (const key of Object.keys(value)) {
      if (!known.includes(key)) problems.push(`${name}.${key} is not a known setting`);
    }
    return value;
  };

  const read = <T>(
    source: Raw,
    key: string,
    path: string,
    fallback: T,
    parse: (value: unknown) => T | undefined,
    expected: string,
  ): T => {
    const value = source[key];
    if (value === undefined) return fallback;
    const parsed = parse(value);
    if (parsed === undefined) {
      problems.push(`${path} must be ${expected}`);
      return fallback;
    }
    return parsed;
  };

  const absolutePath = (value: string, path: string): string => {
    const expanded = expandTilde(value, env);
    // The daemon's working directory is not predictable, so a relative path would point somewhere new on each start.
    if (!isAbsolute(expanded)) problems.push(`${path} must be an absolute path or start with "~/"`);
    return expanded;
  };

  const gitlabRaw = section('gitlab');
  const slackRaw = section('slack');
  const policyRaw = section('policy');
  const pollRaw = section('poll');
  const limitsRaw = section('limits');
  const modelsRaw = section('models');
  const gitRaw = section('git');

  // The host is passed to glab as an argument and used to build URLs, so it must be a bare host name.
  const host = read(
    gitlabRaw,
    'host',
    'gitlab.host',
    'gitlab.com',
    (value) => (typeof value === 'string' && /^[a-z0-9][a-z0-9.-]*(:\d+)?$/i.test(value) ? value : undefined),
    'a host name without scheme or path, for example "gitlab.com"',
  );

  let ownerUserId = '';
  if (slackRaw.ownerUserId === undefined) {
    problems.push('slack.ownerUserId is required (your Slack member id, for example "U012ABC")');
  } else if (typeof slackRaw.ownerUserId === 'string' && /^[UW][A-Z0-9]+$/.test(slackRaw.ownerUserId)) {
    ownerUserId = slackRaw.ownerUserId;
  } else {
    problems.push('slack.ownerUserId must be a Slack member id, for example "U012ABC"');
  }

  let groupIds: string[] = [];
  if (slackRaw.groupIds !== undefined) {
    // The ids go into a search query, so anything but a plain group id is refused.
    if (Array.isArray(slackRaw.groupIds) && slackRaw.groupIds.every((id) => typeof id === 'string' && /^S[A-Z0-9]+$/.test(id))) {
      groupIds = [...new Set(slackRaw.groupIds as string[])];
    } else {
      problems.push('slack.groupIds must be a list of Slack user group ids, for example ["S012ABC"]');
    }
  }

  const policy = { ...DEFAULT_POLICY };
  for (const kind of Object.keys(DEFAULT_POLICY) as ActionKind[]) {
    const value = policyRaw[kind];
    if (value === undefined) continue;
    if (value === 'auto' || value === 'ask') policy[kind] = value;
    else problems.push(`policy.${kind} must be "auto" or "ask"`);
  }

  const poll = {
    gitlabSeconds: read(pollRaw, 'gitlabSeconds', 'poll.gitlabSeconds', 60, wholeNumber(1), 'a whole number of at least 1'),
    slackSeconds: read(pollRaw, 'slackSeconds', 'poll.slackSeconds', 300, wholeNumber(1), 'a whole number of at least 1'),
  };

  const limits = {
    agentRunsPerDay: read(limitsRaw, 'agentRunsPerDay', 'limits.agentRunsPerDay', 500, wholeNumber(0), 'a whole number of at least 0'),
    fixAttemptsPerMr: read(limitsRaw, 'fixAttemptsPerMr', 'limits.fixAttemptsPerMr', 3, wholeNumber(0), 'a whole number of at least 0'),
    runBudgetUsd: read(limitsRaw, 'runBudgetUsd', 'limits.runBudgetUsd', 5, positiveNumber, 'a number above 0'),
  };

  // Every Slack poll is one agent run, so polling alone must not use up the daily cap.
  const slackPollsPerDay = Math.ceil(86400 / poll.slackSeconds);
  if (slackPollsPerDay >= limits.agentRunsPerDay) {
    problems.push(
      `limits.agentRunsPerDay (${limits.agentRunsPerDay}) must be above the ${slackPollsPerDay} Slack polls per day that poll.slackSeconds (${poll.slackSeconds}) causes, because every Slack poll is one agent run`,
    );
  }

  const models = {
    triage: read(modelsRaw, 'triage', 'models.triage', 'haiku', nonEmptyString, 'a non-empty string'),
    work: read(modelsRaw, 'work', 'models.work', 'opus', nonEmptyString, 'a non-empty string'),
  };

  let signingKey: string | null = null;
  if (gitRaw.signingKey !== undefined && gitRaw.signingKey !== null) {
    const value = nonEmptyString(gitRaw.signingKey);
    if (value === undefined) problems.push('git.signingKey must be a path to an SSH public key, or null');
    else signingKey = absolutePath(value, 'git.signingKey');
  }

  let projects: string[] = [];
  if (root.projects !== undefined) {
    const value = root.projects;
    if (Array.isArray(value) && value.every((item) => nonEmptyString(item) !== undefined)) {
      projects = value.map((item: string) => item.trim());
    } else {
      problems.push('projects must be an array of non-empty project path prefixes, for example ["mygroup/"]');
    }
  }

  const stateDir = absolutePath(
    read(root, 'stateDir', 'stateDir', env.STANDIN_STATE_DIR || join(REPO_DIR, '.state'), nonEmptyString, 'a non-empty path'),
    'stateDir',
  );

  let workDir: string | null = null;
  if (root.workDir !== undefined && root.workDir !== null) {
    const value = nonEmptyString(root.workDir);
    if (value === undefined) problems.push('workDir must be a path to the folder that holds your repositories, or null');
    else workDir = absolutePath(value, 'workDir');
  }

  let fileEnv: Record<string, string> = {};
  try {
    const text = readOptional(envPath);
    if (text !== null) {
      fileEnv = parseEnvFile(text);
      if ((statSync(envPath).mode & 0o077) !== 0) {
        log('secrets file is readable by group or others, run: chmod 600 on it', { path: envPath });
      }
    }
  } catch (error) {
    problems.push(`${envPath} could not be read: ${(error as Error).message}`);
  }

  // Problems name the variable and never include its value.
  const secret = (name: string): string => (env[name] || fileEnv[name] || '').trim();
  const slackToken = (name: string, prefix: string): string => {
    const value = secret(name);
    if (value === '') problems.push(`${name} is missing (set it in ${envPath} or the environment)`);
    else if (!value.startsWith(prefix) || /\s/.test(value)) problems.push(`${name} must be a Slack token that starts with "${prefix}"`);
    return value;
  };

  const botToken = slackToken('SLACK_BOT_TOKEN', 'xoxb-');
  const appToken = slackToken('SLACK_APP_TOKEN', 'xapp-');
  const userToken = slackToken('SLACK_USER_TOKEN', 'xoxp-');

  let gitlabTokenValue = secret('GITLAB_TOKEN');
  if (gitlabTokenValue === '') {
    try {
      gitlabTokenValue = glabToken(host).trim();
    } catch {
      // glab is missing or not logged in. Reported below as a missing token.
    }
    if (gitlabTokenValue === '') {
      problems.push(`GITLAB_TOKEN is missing (set it in ${envPath} or the environment, or log in with "glab auth login --hostname ${host}")`);
    }
  }
  if (/\s/.test(gitlabTokenValue)) problems.push('GITLAB_TOKEN must not contain whitespace');

  if (problems.length > 0) {
    throw new Error(`standin configuration has ${problems.length} problem(s):\n${problems.map((p) => `  - ${p}`).join('\n')}`);
  }

  return {
    gitlab: { host, token: gitlabTokenValue },
    slack: { botToken, appToken, userToken, ownerUserId, groupIds },
    policy,
    poll,
    limits,
    models,
    git: { signingKey },
    projects,
    stateDir,
    workDir,
  };
}
