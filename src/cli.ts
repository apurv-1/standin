import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { loadConfig } from './config.ts';
import { openStateStore, runDaemon, setPaused, statusText } from './daemon.ts';
import { doctor } from './doctor.ts';
import type { Config } from './types.ts';

const LABEL = 'com.standin.daemon';
const PLIST = join(homedir(), 'Library', 'LaunchAgents', `${LABEL}.plist`);

const USAGE = `Usage: standin <command>

  run        start the daemon in the foreground
  doctor     check config, tools, and tokens
  status     show paused state, pending approvals, queue, and agent runs
  pause      stop polling and handling events
  resume     continue after a pause
  install    write the macOS LaunchAgent that keeps the daemon running
  uninstall  remove the LaunchAgent`;

function xml(value: string): string {
  return value
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&apos;');
}

function plist(config: Config): string {
  const logFile = join(config.stateDir, 'standin.log');
  const args = [process.execPath, fileURLToPath(import.meta.url), 'run'];
  // launchd starts jobs with a minimal PATH, and the daemon needs claude, git, and glab.
  const env = { PATH: process.env.PATH ?? '', HOME: homedir() };
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>${LABEL}</string>
  <key>ProgramArguments</key>
  <array>
${args.map((arg) => `    <string>${xml(arg)}</string>`).join('\n')}
  </array>
  <key>KeepAlive</key>
  <true/>
  <key>RunAtLoad</key>
  <true/>
  <key>ExitTimeOut</key>
  <integer>30</integer>
  <key>StandardOutPath</key>
  <string>${xml(logFile)}</string>
  <key>StandardErrorPath</key>
  <string>${xml(logFile)}</string>
  <key>EnvironmentVariables</key>
  <dict>
${Object.entries(env)
  .map(([key, value]) => `    <key>${key}</key>\n    <string>${xml(value)}</string>`)
  .join('\n')}
  </dict>
</dict>
</plist>
`;
}

function uid(): number {
  return process.getuid?.() ?? 0;
}

function install(): void {
  const config = loadConfig();
  mkdirSync(config.stateDir, { recursive: true, mode: 0o700 });
  mkdirSync(dirname(PLIST), { recursive: true });
  writeFileSync(PLIST, plist(config));
  console.log(`Wrote ${PLIST}`);
  console.log('Start the daemon with:');
  console.log(`  launchctl bootstrap gui/${uid()} '${PLIST.replaceAll("'", "'\\''")}'`);
}

function uninstall(): void {
  rmSync(PLIST, { force: true });
  console.log(`Removed ${PLIST}`);
  console.log('If the daemon is still running, stop it with:');
  console.log(`  launchctl bootout gui/${uid()}/${LABEL}`);
}

// The running daemon reads the same database, so pause and resume also reach it.
function command(name: 'pause' | 'resume' | 'status'): void {
  const config = loadConfig();
  const store = openStateStore(config);
  try {
    console.log(name === 'status' ? statusText(store, config) : setPaused(store, name === 'pause'));
  } finally {
    store.close();
  }
}

async function main(): Promise<void> {
  const name = process.argv[2];
  switch (name) {
    case 'run':
      await runDaemon();
      return;
    case 'doctor':
      if (!(await doctor())) process.exitCode = 1;
      return;
    case 'status':
    case 'pause':
    case 'resume':
      command(name);
      return;
    case 'install':
      install();
      return;
    case 'uninstall':
      uninstall();
      return;
    default:
      console.error(USAGE);
      process.exitCode = 1;
  }
}

main().catch((err: unknown) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exitCode = 1;
});
