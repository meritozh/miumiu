import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';

import { afterEach, describe, expect, it } from 'vitest';

import { computeAgentConfigPaths, resolveAgentConfig } from '../src/index.js';

const temporaryRoots: string[] = [];

afterEach(async () => {
  await Promise.all(temporaryRoots.splice(0).map((root) => rm(root, { force: true, recursive: true })));
});

async function createTempContext() {
  const root = await mkdtemp(path.join(os.tmpdir(), 'miumiu-agent-config-'));
  temporaryRoots.push(root);

  const homeDir = path.join(root, 'home');
  const cwd = path.join(root, 'workspace', 'project');

  await mkdir(homeDir, { recursive: true });
  await mkdir(cwd, { recursive: true });

  return { cwd, homeDir, root };
}

async function writeMiumiuConfig(baseDir: string, value: unknown) {
  const configDirectory = path.join(baseDir, '.miumiu');
  await mkdir(configDirectory, { recursive: true });
  await writeFile(path.join(configDirectory, 'config.json'), JSON.stringify(value, null, 2));
}

describe('resolveAgentConfig', () => {
  it('returns built-in defaults when config files are missing', async () => {
    const { cwd, homeDir } = await createTempContext();

    expect(computeAgentConfigPaths({ cwd, homeDir })).toEqual({
      globalConfigPath: path.join(homeDir, '.miumiu', 'config.json'),
      projectConfigPath: path.join(cwd, '.miumiu', 'config.json')
    });

    await expect(resolveAgentConfig({ cwd, env: {}, homeDir })).resolves.toEqual({
      activeProfile: 'default',
      initialMessage: undefined,
      model: undefined,
      provider: undefined,
      runtimeRoot: path.join(homeDir, '.miumiu'),
      sessionName: 'miumiu',
      tools: []
    });
  });

  it('applies precedence in order: defaults, global, project, then env', async () => {
    const { cwd, homeDir } = await createTempContext();

    await writeMiumiuConfig(homeDir, {
      agent: {
        defaultProfile: 'global-profile',
        profiles: {
          'global-profile': {
            initialMessage: 'hello from global',
            model: 'global-model',
            provider: 'global-provider',
            sessionName: 'global-session',
            tools: ['global-tool']
          }
        }
      },
      runtime: {
        runtimeRoot: '/global/runtime'
      }
    });

    await writeMiumiuConfig(cwd, {
      agent: {
        defaultProfile: 'project-profile',
        profiles: {
          'project-profile': {
            initialMessage: 'hello from project',
            model: 'project-model',
            provider: 'project-provider',
            sessionName: 'project-session',
            tools: ['project-tool']
          }
        }
      },
      runtime: {
        runtimeRoot: '/project/runtime'
      }
    });

    await expect(
      resolveAgentConfig({
        cwd,
        env: {
          MIUMIU_AGENT_INITIAL_MESSAGE: 'hello from env',
          MIUMIU_AGENT_MODEL: 'env-model',
          MIUMIU_AGENT_PROVIDER: 'env-provider',
          MIUMIU_AGENT_SESSION_NAME: 'env-session',
          MIUMIU_AGENT_TOOLS: 'env-tool-a, env-tool-b',
          MIUMIU_RUNTIME_ROOT: '/env/runtime'
        },
        homeDir
      })
    ).resolves.toEqual({
      activeProfile: 'project-profile',
      initialMessage: 'hello from env',
      model: 'env-model',
      provider: 'env-provider',
      runtimeRoot: '/env/runtime',
      sessionName: 'env-session',
      tools: ['env-tool-a', 'env-tool-b']
    });
  });

  it('selects the active profile from MIUMIU_AGENT_PROFILE', async () => {
    const { cwd, homeDir } = await createTempContext();

    await writeMiumiuConfig(homeDir, {
      agent: {
        defaultProfile: 'global-profile',
        profiles: {
          'env-profile': {
            initialMessage: 'hello from env-profile',
            model: 'env-model',
            provider: 'env-provider',
            sessionName: 'env-session',
            tools: ['env-tool']
          },
          'global-profile': {
            sessionName: 'global-session'
          }
        }
      }
    });

    await expect(
      resolveAgentConfig({
        cwd,
        env: {
          MIUMIU_AGENT_PROFILE: 'env-profile'
        },
        homeDir
      })
    ).resolves.toEqual({
      activeProfile: 'env-profile',
      initialMessage: 'hello from env-profile',
      model: 'env-model',
      provider: 'env-provider',
      runtimeRoot: path.join(homeDir, '.miumiu'),
      sessionName: 'env-session',
      tools: ['env-tool']
    });
  });

  it('fails with a clear error when a config file contains malformed JSON', async () => {
    const { cwd, homeDir } = await createTempContext();
    const configDirectory = path.join(cwd, '.miumiu');
    const configPath = path.join(configDirectory, 'config.json');

    await mkdir(configDirectory, { recursive: true });
    await writeFile(configPath, '{not valid json');

    await expect(resolveAgentConfig({ cwd, env: {}, homeDir })).rejects.toThrow(
      `Invalid miumiu config JSON at ${configPath}`
    );
  });

  it('fails with a clear error when the selected profile does not exist', async () => {
    const { cwd, homeDir } = await createTempContext();

    await writeMiumiuConfig(homeDir, {
      agent: {
        profiles: {
          alpha: {
            sessionName: 'alpha-session'
          },
          beta: {
            sessionName: 'beta-session'
          }
        }
      }
    });

    await expect(
      resolveAgentConfig({
        cwd,
        env: {
          MIUMIU_AGENT_PROFILE: 'ghost'
        },
        homeDir
      })
    ).rejects.toThrow('Unknown miumiu agent profile "ghost". Available profiles: alpha, beta');
  });

  it('fails with a file-specific error when profile tools is not an array of strings', async () => {
    const { cwd, homeDir } = await createTempContext();
    const configPath = path.join(cwd, '.miumiu', 'config.json');

    await writeMiumiuConfig(cwd, {
      agent: {
        profiles: {
          default: {
            tools: 'not-an-array'
          }
        }
      }
    });

    await expect(resolveAgentConfig({ cwd, env: {}, homeDir })).rejects.toThrow(
      `Invalid miumiu config at ${configPath}: agent.profiles.default.tools must be an array of strings`
    );
  });

  it('fails with a file-specific error when profile sessionName is not a string', async () => {
    const { cwd, homeDir } = await createTempContext();
    const configPath = path.join(homeDir, '.miumiu', 'config.json');

    await writeMiumiuConfig(homeDir, {
      agent: {
        profiles: {
          default: {
            sessionName: 123
          }
        }
      }
    });

    await expect(resolveAgentConfig({ cwd, env: {}, homeDir })).rejects.toThrow(
      `Invalid miumiu config at ${configPath}: agent.profiles.default.sessionName must be a string`
    );
  });

  it('fails with a file-specific error when defaultProfile is not a string', async () => {
    const { cwd, homeDir } = await createTempContext();
    const configPath = path.join(homeDir, '.miumiu', 'config.json');

    await writeMiumiuConfig(homeDir, {
      agent: {
        defaultProfile: true,
        profiles: {
          default: {
            sessionName: 'default-session'
          }
        }
      }
    });

    await expect(resolveAgentConfig({ cwd, env: {}, homeDir })).rejects.toThrow(
      `Invalid miumiu config at ${configPath}: agent.defaultProfile must be a string`
    );
  });

  it('merges same-named profiles so project overrides specified fields and keeps global defaults', async () => {
    const { cwd, homeDir } = await createTempContext();

    await writeMiumiuConfig(homeDir, {
      agent: {
        defaultProfile: 'shared',
        profiles: {
          shared: {
            initialMessage: 'hello from global',
            model: 'global-model',
            provider: 'global-provider',
            sessionName: 'global-session',
            tools: ['global-tool']
          }
        }
      },
      runtime: {
        runtimeRoot: '/global/runtime'
      }
    });

    await writeMiumiuConfig(cwd, {
      agent: {
        profiles: {
          shared: {
            sessionName: 'project-session'
          }
        }
      }
    });

    await expect(resolveAgentConfig({ cwd, env: {}, homeDir })).resolves.toEqual({
      activeProfile: 'shared',
      initialMessage: 'hello from global',
      model: 'global-model',
      provider: 'global-provider',
      runtimeRoot: '/global/runtime',
      sessionName: 'project-session',
      tools: ['global-tool']
    });
  });
});
