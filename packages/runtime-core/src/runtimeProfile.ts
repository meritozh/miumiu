import path from 'node:path';

export interface RuntimeProfile {
  productName: 'miumiu';
  runtimeRoot: string;
  sqlitePath: string;
  pidPath: string;
  auditPath: string;
}

export function buildRuntimeProfile(homeDir: string): RuntimeProfile {
  const runtimeRoot = path.join(homeDir, '.miumiu');

  return {
    productName: 'miumiu',
    runtimeRoot,
    sqlitePath: path.join(runtimeRoot, 'state', 'memory.db'),
    pidPath: path.join(runtimeRoot, 'run', 'miumiu.pid'),
    auditPath: path.join(runtimeRoot, 'state', 'memory-audit.jsonl'),
  };
}
