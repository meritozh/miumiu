export type McpTransportType = "stdio" | "http" | "sse";

export interface McpStdioConfig {
  transport: "stdio";
  command: string;
  args?: string[];
  env?: Record<string, string>;
}

export interface McpHttpConfig {
  transport: "http";
  url: string;
  headers?: Record<string, string>;
}

export interface McpSseConfig {
  transport: "sse";
  url: string;
  headers?: Record<string, string>;
}

export type McpServerConfig = McpStdioConfig | McpHttpConfig | McpSseConfig;

export interface McpClientOptions {
  servers: Record<string, McpServerConfig>;
}

export interface McpToolInfo {
  serverName: string;
  toolName: string;
  qualifiedName: string; // "serverName:toolName"
  description: string;
  inputSchema: Record<string, unknown>;
}

export interface McpConnectionStatus {
  serverName: string;
  connected: boolean;
  error?: string;
  toolCount: number;
}
