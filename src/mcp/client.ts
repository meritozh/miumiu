/// <reference path="./sdk-shim.d.ts" />
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { SSEClientTransport } from "@modelcontextprotocol/sdk/client/sse.js";
import type { HookEngine } from "../hooks/engine.ts";
import type {
  McpClientOptions,
  McpConnectionStatus,
  McpServerConfig,
  McpToolInfo,
} from "./types.ts";

export interface McpManager {
  connectAll(): Promise<void>;
  disconnectAll(): Promise<void>;
  getStatuses(): McpConnectionStatus[];
  listTools(): McpToolInfo[];
  callTool(
    qualifiedName: string,
    args: Record<string, unknown>,
  ): Promise<unknown>;
}

interface ConnectionState {
  name: string;
  config: McpServerConfig;
  // deno-lint-ignore no-explicit-any -- SDK Client generic type
  client: any | null;
  connected: boolean;
  error: string | null;
  tools: McpToolInfo[];
}

function createTransport(config: McpServerConfig) {
  if (config.transport === "stdio") {
    return new StdioClientTransport({
      command: config.command,
      args: config.args,
      env: config.env,
    });
  }
  if (config.transport === "http") {
    return new StreamableHTTPClientTransport(new URL(config.url), {
      requestInit: { headers: config.headers },
    });
  }
  return new SSEClientTransport(new URL(config.url), {
    requestInit: { headers: config.headers },
  });
}

export function createMcpManager(
  options: McpClientOptions,
  hookEngine: HookEngine,
): McpManager {
  const states = new Map<string, ConnectionState>();

  for (const [name, config] of Object.entries(options.servers)) {
    states.set(name, {
      name,
      config,
      client: null,
      connected: false,
      error: null,
      tools: [],
    });
  }

  async function connectOne(state: ConnectionState): Promise<void> {
    try {
      const client = new Client({
        name: "miumiu",
        version: "0.1.0",
      });
      const transport = createTransport(state.config);
      await client.connect(transport);

      // Discover tools
      const result = await client.listTools();
      const tools: McpToolInfo[] = result.tools.map(
        (t: { name: string; description?: string; inputSchema: unknown }) => ({
          serverName: state.name,
          toolName: t.name,
          qualifiedName: `${state.name}:${t.name}`,
          description: t.description ?? "",
          inputSchema: (t.inputSchema as Record<string, unknown>) ?? {},
        }),
      );

      state.client = client;
      state.connected = true;
      state.error = null;
      state.tools = tools;

      await hookEngine.emit("mcp:connected", {
        serverName: state.name,
        toolCount: tools.length,
      });
    } catch (err) {
      const error = err instanceof Error ? err.message : String(err);
      state.connected = false;
      state.error = error;
      state.tools = [];
      await hookEngine.emit("mcp:connect_failed", {
        serverName: state.name,
        error,
      });
    }
  }

  return {
    async connectAll(): Promise<void> {
      await Promise.all(
        [...states.values()].map((state) => connectOne(state)),
      );
    },

    async disconnectAll(): Promise<void> {
      for (const state of states.values()) {
        if (state.client) {
          try {
            await state.client.close();
          } catch {
            // ignore
          }
          state.client = null;
          state.connected = false;
        }
      }
    },

    getStatuses(): McpConnectionStatus[] {
      return [...states.values()].map((s) => ({
        serverName: s.name,
        connected: s.connected,
        error: s.error ?? undefined,
        toolCount: s.tools.length,
      }));
    },

    listTools(): McpToolInfo[] {
      const all: McpToolInfo[] = [];
      for (const state of states.values()) {
        all.push(...state.tools);
      }
      return all;
    },

    async callTool(
      qualifiedName: string,
      args: Record<string, unknown>,
    ): Promise<unknown> {
      const [serverName, toolName] = qualifiedName.split(":", 2);
      if (!serverName || !toolName) {
        throw new Error(`invalid qualified tool name: ${qualifiedName}`);
      }
      const state = states.get(serverName);
      if (!state || !state.client) {
        throw new Error(`MCP server '${serverName}' not connected`);
      }

      await hookEngine.emit("mcp:tool_call", {
        serverName,
        toolName,
        args,
      });

      return await state.client.callTool({
        name: toolName,
        arguments: args,
      });
    },
  };
}
