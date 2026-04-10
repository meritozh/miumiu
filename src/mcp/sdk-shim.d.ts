// Type shim for MCP SDK subpath wildcard exports.
//
// Deno's type-checker does not resolve the `./*` wildcard export from
// @modelcontextprotocol/sdk's package.json when the import specifier
// includes a `.js` extension, even though the runtime resolves correctly.
// These ambient module declarations re-export the types from the bare
// (extension-less) subpath so type-checking succeeds.

declare module "@modelcontextprotocol/sdk/client/index.js" {
  export * from "@modelcontextprotocol/sdk/client";
}

declare module "@modelcontextprotocol/sdk/client/stdio.js" {
  export * from "@modelcontextprotocol/sdk/client/stdio";
}

declare module "@modelcontextprotocol/sdk/client/streamableHttp.js" {
  export * from "@modelcontextprotocol/sdk/client/streamableHttp";
}

declare module "@modelcontextprotocol/sdk/client/sse.js" {
  export * from "@modelcontextprotocol/sdk/client/sse";
}
