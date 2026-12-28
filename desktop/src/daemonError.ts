/** Native HTTP failures carry a typed status. NSH test stand-ins only preserve text. */
export function httpStatus(err: unknown): number | null {
  if (err && typeof err === "object" && "status" in err && typeof err.status === "number") return err.status;
  const message = err instanceof Error ? err.message : String(err);
  const match = /\bHTTP (\d{3})\b/.exec(message);
  return match ? Number(match[1]) : null;
}
