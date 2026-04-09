import type { HookEngine } from "../hooks/engine.ts";
import type {
  HousePolicy,
  TicketDomain,
  TicketRequest,
  TicketResult,
} from "./types.ts";

export interface House {
  requestTicket(request: TicketRequest): Promise<TicketResult>;
}

export function createHouse(
  policies: HousePolicy[],
  hookEngine: HookEngine,
): House {
  const policyMap = new Map<string, HousePolicy>();
  for (const policy of policies) {
    policyMap.set(policy.agentType, policy);
  }

  return {
    async requestTicket(request: TicketRequest): Promise<TicketResult> {
      // Emit before hook — can cancel
      const beforeResult = await hookEngine.emitBefore(
        "house:request",
        request,
      );
      if (beforeResult.cancelled) {
        await hookEngine.emit("house:deny", {
          ...request,
          reason: beforeResult.reason,
        });
        return {
          granted: false,
          reason: beforeResult.reason,
          domains: request.domains,
        };
      }

      // Look up policy
      const policy = policyMap.get(request.agentType);
      if (!policy) {
        const reason = `no policy found for agent type '${request.agentType}'`;
        await hookEngine.emit("house:request", request);
        await hookEngine.emit("house:deny", { ...request, reason });
        return { granted: false, reason, domains: request.domains };
      }

      // Check each requested domain
      const allowedSet = new Set<TicketDomain>(policy.allowedDomains);
      for (const domain of request.domains) {
        if (!allowedSet.has(domain)) {
          const reason =
            `domain '${domain}' not allowed for agent type '${request.agentType}'`;
          await hookEngine.emit("house:request", request);
          await hookEngine.emit("house:deny", { ...request, reason });
          return { granted: false, reason, domains: request.domains };
        }
      }

      // Granted
      await hookEngine.emit("house:request", request);
      await hookEngine.emit("house:grant", request);
      return { granted: true, domains: request.domains };
    },
  };
}
