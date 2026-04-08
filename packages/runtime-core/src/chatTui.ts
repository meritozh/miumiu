import os from 'node:os';

import {
  bashTool,
  createAgentSession as createPiAgentSession,
  editTool,
  findTool,
  grepTool,
  InteractiveMode as PiInteractiveMode,
  lsTool,
  readTool,
  type InteractiveModeOptions,
  writeTool
} from '@mariozechner/pi-coding-agent';
import { getModel } from '@mariozechner/pi-ai';

import type { ResolvedAgentConfig } from './agentConfig.js';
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
  agentConfig?: Partial<Pick<ResolvedAgentConfig, 'initialMessage' | 'model' | 'provider' | 'sessionName' | 'tools'>>;
  createAgentSession: (options: CreateAgentSessionOptions) => Promise<{ session: ChatTuiSession }>;
  InteractiveMode: new (
    session: ChatTuiSession,
    options: Pick<InteractiveModeOptions, 'initialMessage'>
  ) => ChatTuiMode;
  resolveConfiguredModel?: (provider: string, model: string) => CreateAgentSessionOptions['model'];
  resolveConfiguredTools?: (toolNames: string[]) => CreateAgentSessionOptions['tools'];
  runtimeDefaults: ChatTuiRuntimeDefaults;
}

interface ResolvedChatTuiLaunchConfig {
  initialMessage: ChatTuiRuntimeDefaults['initialMessage'];
  model?: CreateAgentSessionOptions['model'];
  sessionName: string;
  tools: NonNullable<CreateAgentSessionOptions['tools']>;
}

const builtInToolMap: Record<string, NonNullable<CreateAgentSessionOptions['tools']>[number]> = {
  bash: bashTool,
  edit: editTool,
  find: findTool,
  grep: grepTool,
  ls: lsTool,
  read: readTool,
  write: writeTool
};

function defaultResolveConfiguredModel(provider: string, model: string): CreateAgentSessionOptions['model'] {
  return getModel(provider as Parameters<typeof getModel>[0], model as never);
}

function defaultResolveConfiguredTools(toolNames: string[]): NonNullable<CreateAgentSessionOptions['tools']> {
  return toolNames.map((toolName) => {
    const tool = builtInToolMap[toolName];

    if (tool === undefined) {
      const supportedTools = Object.keys(builtInToolMap).sort().join(', ');
      throw new Error(`Unknown miumiu agent tool "${toolName}". Supported tools: ${supportedTools}`);
    }

    return tool;
  });
}

function resolveChatTuiLaunchConfig({
  agentConfig,
  resolveConfiguredModel,
  resolveConfiguredTools,
  runtimeDefaults
}: Pick<CreateChatTuiLauncherOptions, 'agentConfig' | 'runtimeDefaults'> & {
  resolveConfiguredModel: NonNullable<CreateChatTuiLauncherOptions['resolveConfiguredModel']>;
  resolveConfiguredTools: NonNullable<CreateChatTuiLauncherOptions['resolveConfiguredTools']>;
}): ResolvedChatTuiLaunchConfig {
  const resolvedTools: ResolvedChatTuiLaunchConfig['tools'] =
    agentConfig?.tools !== undefined ? (resolveConfiguredTools(agentConfig.tools) ?? []) : [];

  return {
    initialMessage: agentConfig?.initialMessage ?? runtimeDefaults.initialMessage,
    model:
      agentConfig?.provider !== undefined && agentConfig.model !== undefined
        ? resolveConfiguredModel(agentConfig.provider, agentConfig.model)
        : undefined,
    sessionName: agentConfig?.sessionName ?? runtimeDefaults.appName,
    tools: resolvedTools
  };
}

export function createChatTuiLauncher({
  agentConfig,
  createAgentSession,
  InteractiveMode,
  resolveConfiguredModel = defaultResolveConfiguredModel,
  resolveConfiguredTools = defaultResolveConfiguredTools,
  runtimeDefaults
}: CreateChatTuiLauncherOptions): () => Promise<void> {
  return async function launchChatTui(): Promise<void> {
    const resolvedLaunchConfig = resolveChatTuiLaunchConfig({
      agentConfig,
      resolveConfiguredModel,
      resolveConfiguredTools,
      runtimeDefaults
    });
    const sessionOptions: CreateAgentSessionOptions = {
      agentDir: runtimeDefaults.runtimeRoot,
      cwd: process.cwd(),
      sessionName: resolvedLaunchConfig.sessionName,
      tools: resolvedLaunchConfig.tools
    };

    if (resolvedLaunchConfig.model !== undefined) {
      sessionOptions.model = resolvedLaunchConfig.model;
    }

    const { session } = await createAgentSession(sessionOptions);

    const mode = new InteractiveMode(session, {
      initialMessage: resolvedLaunchConfig.initialMessage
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
