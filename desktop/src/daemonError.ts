/** RPC failures carry a structured code and optional conflict revision. */
export function rpcCode(error: unknown): string | null {
  if (error && typeof error === "object" && "code" in error && typeof error.code === "string")
    return error.code;
  return null;
}
