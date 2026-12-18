// The native bridge reports a daemon refusal as "HTTP <status>: <reason>".

/** The HTTP status a daemon request was refused with, or `null` for any other failure. */
export function httpStatus(err: unknown): number | null {
  const message = err instanceof Error ? err.message : String(err);
  const match = /\bHTTP (\d{3})\b/.exec(message);
  return match ? Number(match[1]) : null;
}
