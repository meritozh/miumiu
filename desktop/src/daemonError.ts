// The native bridge reports a daemon refusal as "HTTP <status>: <reason>".

/** Why the daemon refused a request (the text after its status), or the whole failure's text. */
export function refusalReason(err: unknown): string {
  const message = err instanceof Error ? err.message : String(err);
  return /^HTTP \d{3}: (.*)$/s.exec(message)?.[1] ?? message;
}

/** The HTTP status a daemon request was refused with, or `null` for any other failure. */
export function httpStatus(err: unknown): number | null {
  const message = err instanceof Error ? err.message : String(err);
  const match = /\bHTTP (\d{3})\b/.exec(message);
  return match ? Number(match[1]) : null;
}
