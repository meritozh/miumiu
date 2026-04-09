import type { ToolInterface } from "../types.ts";

export const BUILTIN_INTERFACES: ToolInterface[] = [
  {
    name: "read",
    description: "Read file contents",
    inputSchema: {
      type: "object",
      properties: { path: { type: "string" } },
      required: ["path"],
    },
    outputSchema: { type: "string" },
    requiredTickets: ["read"],
    allowedAgentTypes: ["main", "subagent"],
  },
  {
    name: "write",
    description: "Create or overwrite files",
    inputSchema: {
      type: "object",
      properties: {
        path: { type: "string" },
        content: { type: "string" },
      },
      required: ["path", "content"],
    },
    outputSchema: { type: "object" },
    requiredTickets: ["write"],
    allowedAgentTypes: ["main", "subagent"],
  },
  {
    name: "edit",
    description: "Search-and-replace edits",
    inputSchema: {
      type: "object",
      properties: {
        path: { type: "string" },
        oldText: { type: "string" },
        newText: { type: "string" },
      },
      required: ["path", "oldText", "newText"],
    },
    outputSchema: { type: "object" },
    requiredTickets: ["read", "write"],
    allowedAgentTypes: ["main", "subagent"],
  },
  {
    name: "glob",
    description: "File pattern matching",
    inputSchema: {
      type: "object",
      properties: {
        pattern: { type: "string" },
        path: { type: "string" },
      },
      required: ["pattern"],
    },
    outputSchema: { type: "array" },
    requiredTickets: ["query"],
    allowedAgentTypes: ["main", "subagent"],
  },
  {
    name: "grep",
    description: "Content search",
    inputSchema: {
      type: "object",
      properties: {
        pattern: { type: "string" },
        path: { type: "string" },
      },
      required: ["pattern"],
    },
    outputSchema: { type: "array" },
    requiredTickets: ["query"],
    allowedAgentTypes: ["main", "subagent"],
  },
  {
    name: "task",
    description: "Task management (internal)",
    inputSchema: { type: "object" },
    outputSchema: { type: "object" },
    requiredTickets: [],
    allowedAgentTypes: ["main", "subagent"],
  },
  {
    name: "web_search",
    description: "Web search",
    inputSchema: {
      type: "object",
      properties: { query: { type: "string" } },
      required: ["query"],
    },
    outputSchema: { type: "array" },
    requiredTickets: ["carrier"],
    allowedAgentTypes: ["main"],
  },
  {
    name: "web_fetch",
    description: "Fetch URL content",
    inputSchema: {
      type: "object",
      properties: { url: { type: "string" } },
      required: ["url"],
    },
    outputSchema: { type: "object" },
    requiredTickets: ["carrier"],
    allowedAgentTypes: ["main"],
  },
  {
    name: "notebook",
    description: "Notebook operations",
    inputSchema: { type: "object" },
    outputSchema: { type: "object" },
    requiredTickets: ["read", "write"],
    allowedAgentTypes: ["main", "subagent"],
  },
];
