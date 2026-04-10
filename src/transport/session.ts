import type { Message } from "../llm/types.ts";

export interface Session {
  id: string;
  createdAt: number;
  messages: Message[];
}

export interface SessionManager {
  createSession(): Session;
  getSession(id: string): Session | null;
  appendMessage(id: string, message: Message): void;
  getHistory(id: string): Message[];
  listSessions(): Session[];
  deleteSession(id: string): void;
}

export function createSessionManager(): SessionManager {
  const sessions = new Map<string, Session>();

  return {
    createSession(): Session {
      const session: Session = {
        id: crypto.randomUUID(),
        createdAt: Date.now(),
        messages: [],
      };
      sessions.set(session.id, session);
      return session;
    },

    getSession(id: string): Session | null {
      return sessions.get(id) ?? null;
    },

    appendMessage(id: string, message: Message): void {
      const session = sessions.get(id);
      if (session) {
        session.messages.push(message);
      }
    },

    getHistory(id: string): Message[] {
      return sessions.get(id)?.messages ?? [];
    },

    listSessions(): Session[] {
      return [...sessions.values()];
    },

    deleteSession(id: string): void {
      sessions.delete(id);
    },
  };
}
