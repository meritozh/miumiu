import type { ToolImplementation, ToolResult } from "../types.ts";

export function createReadTool(): ToolImplementation {
  return {
    interfaceName: "read",
    priority: 10,
    async execute(input): Promise<ToolResult> {
      try {
        const path = input.path as string;
        const content = await Deno.readTextFile(path);
        return { success: true, output: content };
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

export function createWriteTool(): ToolImplementation {
  return {
    interfaceName: "write",
    priority: 10,
    async execute(input): Promise<ToolResult> {
      try {
        const path = input.path as string;
        const content = input.content as string;
        const dir = path.substring(0, path.lastIndexOf("/"));
        if (dir) {
          await Deno.mkdir(dir, { recursive: true }).catch(() => {});
        }
        await Deno.writeTextFile(path, content);
        return {
          success: true,
          output: { path, bytesWritten: content.length },
        };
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

export function createEditTool(): ToolImplementation {
  return {
    interfaceName: "edit",
    priority: 10,
    async execute(input): Promise<ToolResult> {
      try {
        const path = input.path as string;
        const oldText = input.oldText as string;
        const newText = input.newText as string;
        const content = await Deno.readTextFile(path);
        if (!content.includes(oldText)) {
          return {
            success: false,
            output: null,
            error: "old text not found in file",
          };
        }
        const updated = content.replace(oldText, newText);
        await Deno.writeTextFile(path, updated);
        return { success: true, output: { path, replaced: true } };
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
