import type { ToolRegistry } from "./registry.ts";
import { BUILTIN_INTERFACES } from "./interfaces/mod.ts";
import {
  createEditTool,
  createGlobTool,
  createGrepTool,
  createReadTool,
  createWriteTool,
} from "./implementations/mod.ts";

const BUILTIN_IMPL_NAMES = new Set([
  "read",
  "write",
  "edit",
  "glob",
  "grep",
]);

/**
 * Register the 5 built-in tool interfaces (read/write/edit/glob/grep) and
 * their implementations. The other interfaces in BUILTIN_INTERFACES (task,
 * web_search, web_fetch, notebook) are declared but have no implementations
 * yet, so they are intentionally NOT registered here.
 */
export function registerBuiltinImplementations(registry: ToolRegistry): void {
  for (const iface of BUILTIN_INTERFACES) {
    if (BUILTIN_IMPL_NAMES.has(iface.name)) {
      registry.registerInterface(iface);
    }
  }
  registry.registerImplementation(createReadTool());
  registry.registerImplementation(createWriteTool());
  registry.registerImplementation(createEditTool());
  registry.registerImplementation(createGlobTool());
  registry.registerImplementation(createGrepTool());
}
