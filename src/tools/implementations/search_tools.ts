import type { ToolImplementation, ToolResult } from "../types.ts";
import { join } from "node:path";

export function createGlobTool(): ToolImplementation {
  return {
    interfaceName: "glob",
    priority: 10,
    async execute(input, context): Promise<ToolResult> {
      try {
        const pattern = input.pattern as string;
        const searchPath = (input.path as string) ?? context.workingDir;
        const matches: string[] = [];
        await walkAndMatch(searchPath, pattern, matches);
        return { success: true, output: matches };
      } catch (err) {
        return {
          success: false,
          output: null,
          error: err instanceof Error ? err.message : String(err),
        };
      }
    },
  };
}

async function walkAndMatch(
  dir: string,
  pattern: string,
  results: string[],
): Promise<void> {
  // Simple glob: supports ** and * patterns
  for await (const entry of Deno.readDir(dir)) {
    const fullPath = join(dir, entry.name);
    if (entry.isDirectory) {
      if (pattern.includes("**")) {
        await walkAndMatch(fullPath, pattern, results);
      }
    } else if (entry.isFile) {
      if (matchGlob(entry.name, pattern)) {
        results.push(fullPath);
      }
    }
  }
}

function matchGlob(filename: string, pattern: string): boolean {
  // Extract the file extension pattern (e.g., "*.ts" from "**/*.ts")
  const parts = pattern.split("/");
  const filePattern = parts[parts.length - 1] ?? pattern;
  if (filePattern.startsWith("*.")) {
    const ext = filePattern.slice(1);
    return filename.endsWith(ext);
  }
  if (filePattern === "*") return true;
  return filename === filePattern;
}

export function createGrepTool(): ToolImplementation {
  return {
    interfaceName: "grep",
    priority: 10,
    async execute(input, context): Promise<ToolResult> {
      try {
        const pattern = input.pattern as string;
        const searchPath = (input.path as string) ?? context.workingDir;
        const regex = new RegExp(pattern);
        const matches: Array<{ file: string; line: number; text: string }> = [];
        await grepDir(searchPath, regex, matches);
        return { success: true, output: matches };
      } catch (err) {
        return {
          success: false,
          output: null,
          error: err instanceof Error ? err.message : String(err),
        };
      }
    },
  };
}

async function grepDir(
  dir: string,
  pattern: RegExp,
  results: Array<{ file: string; line: number; text: string }>,
): Promise<void> {
  for await (const entry of Deno.readDir(dir)) {
    const fullPath = join(dir, entry.name);
    if (entry.isDirectory) {
      await grepDir(fullPath, pattern, results);
    } else if (entry.isFile) {
      try {
        const content = await Deno.readTextFile(fullPath);
        const lines = content.split("\n");
        for (let i = 0; i < lines.length; i++) {
          const line = lines[i]!;
          if (pattern.test(line)) {
            results.push({ file: fullPath, line: i + 1, text: line });
          }
        }
      } catch {
        // Skip unreadable files
      }
    }
  }
}
