import type { HookEngine } from "../hooks/engine.ts";
import type { House } from "../house/broker.ts";
import type {
  ToolExecutionContext,
  ToolImplementation,
  ToolInterface,
  ToolResult,
} from "./types.ts";

export interface ToolRegistry {
  registerInterface(iface: ToolInterface): void;
  registerImplementation(impl: ToolImplementation): void;
  getInterface(name: string): ToolInterface | undefined;
  execute(
    toolName: string,
    input: Record<string, unknown>,
    context: ToolExecutionContext,
  ): Promise<ToolResult>;
  listAvailable(): ToolInterface[];
}

export function createToolRegistry(
  house: House,
  hookEngine: HookEngine,
): ToolRegistry {
  const interfaces = new Map<string, ToolInterface>();
  const implementations = new Map<string, ToolImplementation[]>();

  function resolveImplementation(
    interfaceName: string,
  ): ToolImplementation | undefined {
    const impls = implementations.get(interfaceName);
    if (!impls || impls.length === 0) return undefined;
    return impls.reduce((best, impl) =>
      impl.priority > best.priority ? impl : best
    );
  }

  return {
    registerInterface(iface: ToolInterface): void {
      interfaces.set(iface.name, iface);
    },

    registerImplementation(impl: ToolImplementation): void {
      const existing = implementations.get(impl.interfaceName) ?? [];
      existing.push(impl);
      implementations.set(impl.interfaceName, existing);
    },

    getInterface(name: string): ToolInterface | undefined {
      return interfaces.get(name);
    },

    async execute(
      toolName: string,
      input: Record<string, unknown>,
      context: ToolExecutionContext,
    ): Promise<ToolResult> {
      const iface = interfaces.get(toolName);
      if (!iface) {
        return {
          success: false,
          output: null,
          error: `unknown tool: ${toolName}`,
        };
      }

      // Check agent type
      if (!iface.allowedAgentTypes.includes(context.agentType)) {
        return {
          success: false,
          output: null,
          error:
            `agent type '${context.agentType}' not allowed for tool '${toolName}'`,
        };
      }

      // Resolve implementation
      const impl = resolveImplementation(toolName);
      if (!impl) {
        return {
          success: false,
          output: null,
          error: `no implementation available for tool '${toolName}'`,
        };
      }

      // Request House tickets
      if (iface.requiredTickets.length > 0) {
        const ticket = await house.requestTicket({
          agentId: context.agentId,
          agentType: context.agentType,
          toolName,
          domains: iface.requiredTickets,
        });

        if (!ticket.granted) {
          return {
            success: false,
            output: null,
            error: `permission denied: ${ticket.reason}`,
          };
        }
      }

      // Emit tool:before (before hook can cancel)
      const beforeResult = await hookEngine.emitBefore("tool:before", {
        toolName,
        input,
        context,
      });
      if (beforeResult.cancelled) {
        return {
          success: false,
          output: null,
          error: `cancelled by hook: ${beforeResult.reason}`,
        };
      }
      await hookEngine.emit("tool:before", { toolName, input, context });

      // Execute
      try {
        const result = await impl.execute(input, context);
        await hookEngine.emit("tool:after", {
          toolName,
          input,
          context,
          result,
        });
        return result;
      } catch (err) {
        const error = err instanceof Error ? err.message : String(err);
        await hookEngine.emit("tool:after", {
          toolName,
          input,
          context,
          error,
        });
        return { success: false, output: null, error };
      }
    },

    listAvailable(): ToolInterface[] {
      const available: ToolInterface[] = [];
      for (const iface of interfaces.values()) {
        if (resolveImplementation(iface.name)) {
          available.push(iface);
        }
      }
      return available;
    },
  };
}
