import { join } from "node:path";

export interface RuntimePaths {
  root: string;
  config: string;
  stateDir: string;
  memoryDb: string;
  dataDir: string;
  memoryDir: string;
  knowledgeDir: string;
  agentsDir: string;
  conversationsDir: string;
  profileMd: string;
  indexMd: string;
  runDir: string;
  pidFile: string;
  daemonLog: string;
  skillsDir: string;
  hooksDir: string;
}

export function resolveRuntimePaths(root: string): RuntimePaths {
  const stateDir = join(root, "state");
  const dataDir = join(root, "data");
  const memoryDir = join(dataDir, "memory");
  const runDir = join(root, "run");

  return {
    root,
    config: join(root, "config.json"),
    stateDir,
    memoryDb: join(stateDir, "memory.db"),
    dataDir,
    memoryDir,
    knowledgeDir: join(memoryDir, "knowledge"),
    agentsDir: join(memoryDir, "agents"),
    conversationsDir: join(memoryDir, "conversations"),
    profileMd: join(memoryDir, "profile.md"),
    indexMd: join(memoryDir, "index.md"),
    runDir,
    pidFile: join(runDir, "miumiu.pid"),
    daemonLog: join(runDir, "daemon.log"),
    skillsDir: join(root, "skills"),
    hooksDir: join(root, "hooks"),
  };
}

export function bootstrapDirectories(paths: RuntimePaths): void {
  const dirs = [
    paths.stateDir,
    paths.knowledgeDir,
    paths.agentsDir,
    paths.conversationsDir,
    paths.runDir,
    paths.skillsDir,
    paths.hooksDir,
  ];

  for (const dir of dirs) {
    Deno.mkdirSync(dir, { recursive: true });
  }
}

export function getDefaultRoot(): string {
  const home = Deno.env.get("HOME") ?? Deno.env.get("USERPROFILE") ?? "";
  return join(home, ".miumiu");
}
