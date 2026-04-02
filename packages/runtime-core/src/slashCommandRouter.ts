export type NormalizedInput =
  | { kind: 'chat'; text: string }
  | { kind: 'skill'; name: string; args: string[] };

export function normalizeSlashInput(input: string): NormalizedInput {
  const trimmed = input.trim();

  if (!trimmed.startsWith('/')) {
    return {
      kind: 'chat',
      text: trimmed,
    };
  }

  const [command, ...args] = trimmed.slice(1).split(/\s+/).filter(Boolean);

  if (!command) {
    return {
      kind: 'chat',
      text: trimmed,
    };
  }

  return {
    kind: 'skill',
    name: command,
    args,
  };
}
