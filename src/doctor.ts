import { execFile } from 'node:child_process';
import { existsSync, mkdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { WebClient } from '@slack/web-api';
import { configDir, loadConfig } from './config.ts';
import { createGitlab } from './gitlab.ts';
import { USER_READ_SCOPES } from './slackApi.ts';
import type { Config } from './types.ts';

const run = promisify(execFile);
// A diagnostic reports the first network failure. The library default retries for about thirty minutes.
const noRetry = { retryConfig: { retries: 0 } };

/** Splits the output of "git var GIT_COMMITTER_IDENT" into name and email. Null when it has another shape. */
export function parseIdent(output: string): { name: string; email: string } | null {
  const match = /^(.*) <(.*)> \d+ [+-]\d{4}$/.exec(output.trim());
  return match ? { name: match[1] ?? '', email: match[2] ?? '' } : null;
}

async function version(command: string): Promise<string> {
  const { stdout } = await run(command, ['--version'], { timeout: 15_000 });
  return stdout.trim().split('\n')[0] ?? '';
}

/**
 * Runs one check and prints its result. `fn` returns a short detail text or throws.
 * Extra lines of an error message are indented under the FAIL line.
 */
async function check(name: string, hint: string, fn: () => Promise<string> | string): Promise<boolean> {
  try {
    const detail = await fn();
    console.log(`ok    ${name}${detail ? ` - ${detail}` : ''}`);
    return true;
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    const reason = message.trimEnd().split('\n').join('\n    ');
    console.log(`FAIL  ${name} - ${reason}\n      Fix: ${hint}`);
    return false;
  }
}

/** Checks the setup without spending a model call. Returns true when every check passed. */
export async function doctor(): Promise<boolean> {
  const results: boolean[] = [];
  let config: Config | null = null;

  results.push(
    await check('config', `create or correct the config file in ${configDir()}`, () => {
      config = loadConfig();
      return `state in ${config.stateDir}`;
    }),
    await check('node', 'install Node 24 or newer', () => {
      const major = Number(process.versions.node.split('.')[0]);
      if (!(major >= 24)) throw new Error(`Node ${process.versions.node} is too old`);
      return process.versions.node;
    }),
    await check('claude', 'install Claude Code and make sure "claude" is on PATH', () => version('claude')),
    await check('git', 'install git and make sure it is on PATH', () => version('git')),
  );

  // TypeScript cannot see the assignment inside the callback above.
  const loaded = config as Config | null;
  if (!loaded) {
    console.log('skip  GitLab and Slack checks need a working config');
    return false;
  }

  const { slack } = loaded;
  const envFile = join(configDir(), '.env');
  results.push(
    await check(
      'gitlab token',
      `set GITLAB_TOKEN in ${envFile} to a personal access token with the "api" scope for ${loaded.gitlab.host}, or run "glab auth login --hostname ${loaded.gitlab.host}"`,
      async () => `signed in as ${await createGitlab(loaded).me()}`,
    ),
    await check(
      'slack bot token',
      `set SLACK_BOT_TOKEN in ${envFile} to the xoxb- token of the standin app, with the im:write and chat:write scopes`,
      async () => {
        const bot = new WebClient(slack.botToken, noRetry);
        const auth = await bot.auth.test();
        const dm = await bot.conversations.open({ users: slack.ownerUserId });
        if (!dm.channel?.id) throw new Error('could not open the DM with the owner');
        return `bot ${auth.user ?? auth.user_id ?? 'unknown'}, owner DM ${dm.channel.id}`;
      },
    ),
    await check(
      'slack user token',
      `set SLACK_USER_TOKEN in ${envFile} to your own xoxp- token, and slack.ownerUserId in config.json to your own Slack user id`,
      async () => {
        const auth = await new WebClient(slack.userToken, noRetry).auth.test();
        if (auth.user_id !== slack.ownerUserId) {
          throw new Error(`the token belongs to ${auth.user_id ?? 'an unknown user'}, not to ${slack.ownerUserId}`);
        }
        return `posts as ${auth.user ?? auth.user_id}`;
      },
    ),
    await check(
      'slack read scopes',
      `add the missing user token scopes to the standin app (see slack-app-manifest.yaml), reinstall it, and put the new xoxp- token in ${envFile}`,
      async () => {
        const auth = await new WebClient(slack.userToken, noRetry).auth.test();
        const granted = new Set(auth.response_metadata?.scopes ?? []);
        const missing = USER_READ_SCOPES.filter((scope) => !granted.has(scope));
        if (missing.length > 0) throw new Error(`the user token is missing ${missing.join(', ')}`);
        // One real search, so a token that has the scope but cannot search shows up here and not in the daemon log.
        await new WebClient(slack.userToken, noRetry).search.messages({ query: `<@${slack.ownerUserId}>`, count: 1 });
        return `can search, read threads, and look up channels and people`;
      },
    ),
    await check(
      'slack app token',
      `set SLACK_APP_TOKEN in ${envFile} to an app-level xapp- token of the standin app, created with the connections:write scope`,
      async () => {
        // Only asks Slack for a WebSocket URL and never connects, so a running daemon is not disturbed.
        await new WebClient(slack.appToken, noRetry).apps.connections.open();
        return 'can open a Socket Mode connection';
      },
    ),
  );

  results.push(
    await check(
      'git identity',
      `set user.name and user.email in your git config so they apply under ${loaded.stateDir}, for example with includeIf "gitdir:${loaded.stateDir}/"`,
      async () => {
        // includeIf "gitdir:" conditions match on the git dir, so resolve the identity where the managed clones live.
        // The git dir itself does not have to exist, but git rejects it when its parent is missing, as on a fresh install.
        // The daemon creates the same folders on its first run.
        const reposRoot = join(loaded.stateDir, 'repos');
        mkdirSync(reposRoot, { recursive: true, mode: 0o700 });
        const env: NodeJS.ProcessEnv = { ...process.env, GIT_DIR: join(reposRoot, 'doctor.git') };
        delete env.GIT_WORK_TREE;
        const { stdout } = await run('git', ['var', 'GIT_COMMITTER_IDENT'], { env, timeout: 15_000 });
        const ident = parseIdent(stdout);
        if (!ident) throw new Error('could not read the committer identity');
        return `commits as ${ident.name} <${ident.email}>`;
      },
    ),
  );

  const { signingKey } = loaded.git;
  if (signingKey !== null) {
    results.push(
      await check('signing key', 'point git.signingKey at an existing SSH public key, or set it to null', () => {
        if (!existsSync(signingKey)) throw new Error(`${signingKey} does not exist`);
        return signingKey;
      }),
    );
  }

  const { workDir } = loaded;
  if (workDir !== null) {
    results.push(
      await check('work directory', 'point workDir at the folder that holds your repositories, or set it to null', () => {
        if (!existsSync(workDir)) throw new Error(`${workDir} does not exist`);
        if (!statSync(workDir).isDirectory()) throw new Error(`${workDir} is not a directory`);
        return workDir;
      }),
    );
  }

  return results.every(Boolean);
}
