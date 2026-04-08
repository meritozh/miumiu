import { readFile } from 'node:fs/promises';
import path from 'node:path';

export interface AgentProfileConfig {
  initialMessage?: string;
  model?: string;
  provider?: string;
  sessionName?: string;
  tools?: string[];
}

export interface AgentConfigFile {
  agent?: {
    defaultProfile?: string;
    profiles?: Record<string, AgentProfileConfig>;
  };
  runtime?: {
    runtimeRoot?: string;
  };
}

export interface AgentConfigPaths {
  globalConfigPath: string;
  projectConfigPath: string;
}

export interface ResolveAgentConfigOptions {
  cwd: string;
  env: Record<string, string | undefined>;
  homeDir: string;
}

export interface ResolvedAgentConfig {
  activeProfile: string;
  initialMessage?: string;
  model?: string;
  provider?: string;
  runtimeRoot: string;
  sessionName: string;
  tools: string[];
}

const DEFAULT_PROFILE_NAME = 'default';

export function computeAgentConfigPaths({ cwd, homeDir }: Pick<ResolveAgentConfigOptions, 'cwd' | 'homeDir'>): AgentConfigPaths {
  return {
    globalConfigPath: path.join(homeDir, '.miumiu', 'config.json'),
    projectConfigPath: path.join(cwd, '.miumiu', 'config.json')
  };
}

export async function resolveAgentConfig({ cwd, env, homeDir }: ResolveAgentConfigOptions): Promise<ResolvedAgentConfig> {
  const paths = computeAgentConfigPaths({ cwd, homeDir });
  const [globalConfig, projectConfig] = await Promise.all([
    readConfigFile(paths.globalConfigPath),
    readConfigFile(paths.projectConfigPath)
  ]);

  const mergedConfig = mergeConfigFiles(globalConfig, projectConfig);
  const activeProfile = env.MIUMIU_AGENT_PROFILE ?? mergedConfig.agent?.defaultProfile ?? DEFAULT_PROFILE_NAME;
  const availableProfiles = mergedConfig.agent?.profiles ?? {};

  if (activeProfile !== DEFAULT_PROFILE_NAME && !(activeProfile in availableProfiles)) {
    const availableProfileList = Object.keys(availableProfiles).sort().join(', ') || '(none)';
    throw new Error(
      `Unknown miumiu agent profile "${activeProfile}". Available profiles: ${availableProfileList}`
    );
  }

  const selectedProfile = availableProfiles[activeProfile] ?? {};
  const runtimeRoot = env.MIUMIU_RUNTIME_ROOT ?? mergedConfig.runtime?.runtimeRoot ?? path.join(homeDir, '.miumiu');
  const tools = parseTools(env.MIUMIU_AGENT_TOOLS) ?? selectedProfile.tools ?? [];

  return {
    activeProfile,
    initialMessage: env.MIUMIU_AGENT_INITIAL_MESSAGE ?? selectedProfile.initialMessage,
    model: env.MIUMIU_AGENT_MODEL ?? selectedProfile.model,
    provider: env.MIUMIU_AGENT_PROVIDER ?? selectedProfile.provider,
    runtimeRoot,
    sessionName: env.MIUMIU_AGENT_SESSION_NAME ?? selectedProfile.sessionName ?? 'miumiu',
    tools
  };
}

async function readConfigFile(configPath: string): Promise<AgentConfigFile> {
  let source: string;

  try {
    source = await readFile(configPath, 'utf8');
  } catch (error) {
    if (isMissingFileError(error)) {
      return {};
    }

    throw error;
  }

  let parsed: unknown;

  try {
    parsed = JSON.parse(source) as unknown;
  } catch {
    throw new Error(`Invalid miumiu config JSON at ${configPath}`);
  }

  return normalizeConfigFile(parsed, configPath);
}

function normalizeConfigFile(value: unknown, configPath: string): AgentConfigFile {
  if (!isPlainObject(value)) {
    throw invalidConfigError(configPath, 'config root must be a JSON object');
  }

  const config: AgentConfigFile = {};

  if (value.agent !== undefined) {
    if (!isPlainObject(value.agent)) {
      throw invalidConfigError(configPath, 'agent must be a JSON object');
    }

    const agent: AgentConfigFile['agent'] = {};

    if (value.agent.defaultProfile !== undefined) {
      if (typeof value.agent.defaultProfile !== 'string') {
        throw invalidConfigError(configPath, 'agent.defaultProfile must be a string');
      }

      agent.defaultProfile = value.agent.defaultProfile;
    }

    if (value.agent.profiles !== undefined) {
      if (!isPlainObject(value.agent.profiles)) {
        throw invalidConfigError(configPath, 'agent.profiles must be a JSON object');
      }

      agent.profiles = Object.fromEntries(
        Object.entries(value.agent.profiles).map(([profileName, profileValue]) => [
          profileName,
          normalizeProfileConfig(profileValue, profileName, configPath)
        ])
      );
    }

    config.agent = agent;
  }

  if (value.runtime !== undefined) {
    if (!isPlainObject(value.runtime)) {
      throw invalidConfigError(configPath, 'runtime must be a JSON object');
    }

    const runtime: AgentConfigFile['runtime'] = {};

    if (value.runtime.runtimeRoot !== undefined) {
      if (typeof value.runtime.runtimeRoot !== 'string') {
        throw invalidConfigError(configPath, 'runtime.runtimeRoot must be a string');
      }

      runtime.runtimeRoot = value.runtime.runtimeRoot;
    }

    config.runtime = runtime;
  }

  return config;
}

function normalizeProfileConfig(value: unknown, profileName: string, configPath: string): AgentProfileConfig {
  const fieldPathPrefix = `agent.profiles.${profileName}`;

  if (!isPlainObject(value)) {
    throw invalidConfigError(configPath, `${fieldPathPrefix} must be a JSON object`);
  }

  const profile: AgentProfileConfig = {};

  if (value.initialMessage !== undefined) {
    profile.initialMessage = normalizeStringField(value.initialMessage, `${fieldPathPrefix}.initialMessage`, configPath);
  }

  if (value.model !== undefined) {
    profile.model = normalizeStringField(value.model, `${fieldPathPrefix}.model`, configPath);
  }

  if (value.provider !== undefined) {
    profile.provider = normalizeStringField(value.provider, `${fieldPathPrefix}.provider`, configPath);
  }

  if (value.sessionName !== undefined) {
    profile.sessionName = normalizeStringField(value.sessionName, `${fieldPathPrefix}.sessionName`, configPath);
  }

  if (value.tools !== undefined) {
    if (!Array.isArray(value.tools) || value.tools.some((tool) => typeof tool !== 'string')) {
      throw invalidConfigError(configPath, `${fieldPathPrefix}.tools must be an array of strings`);
    }

    profile.tools = [...value.tools];
  }

  return profile;
}

function normalizeStringField(value: unknown, fieldPath: string, configPath: string): string {
  if (typeof value !== 'string') {
    throw invalidConfigError(configPath, `${fieldPath} must be a string`);
  }

  return value;
}

function mergeConfigFiles(globalConfig: AgentConfigFile, projectConfig: AgentConfigFile): AgentConfigFile {
  return {
    agent: {
      defaultProfile: projectConfig.agent?.defaultProfile ?? globalConfig.agent?.defaultProfile,
      profiles: mergeProfiles(globalConfig.agent?.profiles, projectConfig.agent?.profiles)
    },
    runtime: {
      runtimeRoot: projectConfig.runtime?.runtimeRoot ?? globalConfig.runtime?.runtimeRoot
    }
  };
}

function mergeProfiles(
  globalProfiles: Record<string, AgentProfileConfig> | undefined,
  projectProfiles: Record<string, AgentProfileConfig> | undefined
): Record<string, AgentProfileConfig> {
  const mergedProfiles: Record<string, AgentProfileConfig> = {
    ...(globalProfiles ?? {})
  };

  for (const [profileName, profileConfig] of Object.entries(projectProfiles ?? {})) {
    mergedProfiles[profileName] = {
      ...(mergedProfiles[profileName] ?? {}),
      ...profileConfig
    };
  }

  return mergedProfiles;
}

function parseTools(toolsValue: string | undefined): string[] | undefined {
  return toolsValue === undefined
    ? undefined
    : toolsValue
        .split(',')
        .map((tool) => tool.trim())
        .filter(Boolean);
}

function invalidConfigError(configPath: string, message: string): Error {
  return new Error(`Invalid miumiu config at ${configPath}: ${message}`);
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isMissingFileError(error: unknown): error is NodeJS.ErrnoException {
  return error instanceof Error && 'code' in error && error.code === 'ENOENT';
}
