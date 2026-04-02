import os from 'node:os';

import {
  createAgentSession as createPiAgentSession,
  InteractiveMode as PiInteractiveMode,
  type InteractiveModeOptions
} from '@mariozechner/pi-coding-agent';

import { buildRuntimeProfile } from './runtimeProfile.js';

export interface ChatTuiRuntimeDefaults {
  appName: 'miumiu';
  runtimeRoot: string;
  initialMessage?: string;
  footerHint?: string;
}

type ChatTuiSession = Awaited<ReturnType<typeof createPiAgentSession>>['session'];
type CreateAgentSessionOptions = NonNullable<Parameters<typeof createPiAgentSession>[0]> & {
  sessionName: string;
};

interface ChatTuiMode {
  run(): Promise<void>;
}

interface CreateChatTuiLauncherOptions {
  createAgentSession: (options: CreateAgentSessionOptions) => Promise<{ session: ChatTuiSession }>;
  InteractiveMode: new (
    session: ChatTuiSession,
    options: Pick<InteractiveModeOptions, 'initialMessage'>
  ) => ChatTuiMode;
  runtimeDefaults: ChatTuiRuntimeDefaults;
}

export function createChatTuiLauncher({
  createAgentSession,
  InteractiveMode,
  runtimeDefaults
}: CreateChatTuiLauncherOptions): () => Promise<void> {
  return async function launchChatTui(): Promise<void> {
    const { session } = await createAgentSession({
      agentDir: runtimeDefaults.runtimeRoot,
      cwd: process.cwd(),
      sessionName: runtimeDefaults.appName,
      tools: []
    });

    const mode = new InteractiveMode(session, {
      initialMessage: runtimeDefaults.initialMessage
    });

    await mode.run();
  };
}

const defaultRuntimeProfile = buildRuntimeProfile(os.homedir());

export const defaultChatTuiRuntimeDefaults: ChatTuiRuntimeDefaults = {
  appName: 'miumiu',
  runtimeRoot: defaultRuntimeProfile.runtimeRoot,
  initialMessage: undefined,
  footerHint: 'Memory audit coming soon'
};

export const launchChatTui = createChatTuiLauncher({
  createAgentSession: createPiAgentSession as CreateChatTuiLauncherOptions['createAgentSession'],
  InteractiveMode: PiInteractiveMode as CreateChatTuiLauncherOptions['InteractiveMode'],
  runtimeDefaults: defaultChatTuiRuntimeDefaults
});
