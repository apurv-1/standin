// Last line of defense: a token that slips into a message or an error text must not reach the log file.
const TOKEN_PATTERN = /\b(?:xox[a-z]|xapp|glpat)-[A-Za-z0-9_-]+/g;

function serialize(extra: Record<string, unknown>): string {
  try {
    // Errors have no enumerable fields, so JSON.stringify would print them as {}.
    return JSON.stringify(extra, (_key, value: unknown) => (value instanceof Error ? value.message : value));
  } catch {
    return '{"logError":"extra could not be serialized"}';
  }
}

/** Writes one line to stderr: ISO time, message, and `extra` as compact JSON. */
export function log(message: string, extra?: Record<string, unknown>): void {
  const parts = [new Date().toISOString(), message];
  if (extra !== undefined) parts.push(serialize(extra));
  // Collapse newlines in the message so one call is always one line.
  const line = parts.join(' ').replace(/\r?\n/g, '\\n').replace(TOKEN_PATTERN, '[redacted]');
  process.stderr.write(`${line}\n`);
}
