import { join } from "node:path";

export function writeKnowledge(
  knowledgeDir: string,
  filename: string,
  content: string,
): void {
  Deno.mkdirSync(knowledgeDir, { recursive: true });
  Deno.writeTextFileSync(join(knowledgeDir, filename), content);
}

export function readKnowledge(
  knowledgeDir: string,
  filename: string,
): string | null {
  try {
    return Deno.readTextFileSync(join(knowledgeDir, filename));
  } catch {
    return null;
  }
}

export function listKnowledge(knowledgeDir: string): string[] {
  try {
    const entries: string[] = [];
    for (const entry of Deno.readDirSync(knowledgeDir)) {
      if (entry.isFile && entry.name.endsWith(".md")) {
        entries.push(entry.name);
      }
    }
    return entries.sort();
  } catch {
    return [];
  }
}
