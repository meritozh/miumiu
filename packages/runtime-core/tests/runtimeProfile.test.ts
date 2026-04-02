import { describe, expect, it } from 'vitest';
import { buildRuntimeProfile } from '../src/runtimeProfile.js';

describe('buildRuntimeProfile', () => {
  it('derives local-only paths for daemon, sqlite, and audit state', () => {
    const profile = buildRuntimeProfile('/tmp/miumiu-home');

    expect(profile.productName).toBe('miumiu');
    expect(profile.runtimeRoot).toBe('/tmp/miumiu-home/.miumiu');
    expect(profile.sqlitePath).toBe('/tmp/miumiu-home/.miumiu/state/memory.db');
    expect(profile.pidPath).toBe('/tmp/miumiu-home/.miumiu/run/miumiu.pid');
    expect(profile.auditPath).toBe('/tmp/miumiu-home/.miumiu/state/memory-audit.jsonl');
  });
});
