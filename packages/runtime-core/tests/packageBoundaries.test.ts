import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { describe, expect, it } from 'vitest';

const testDirectory = path.dirname(fileURLToPath(import.meta.url));
const workspaceRoot = path.resolve(testDirectory, '../../..');

describe('package boundaries', () => {
  it('keeps runtime-core on public memory entrypoints', async () => {
    const sessionHostSource = await readFile(
      path.join(workspaceRoot, 'packages/runtime-core/src/piSessionHost.ts'),
      'utf8'
    );
    const runtimeCorePackage = JSON.parse(
      await readFile(path.join(workspaceRoot, 'packages/runtime-core/package.json'), 'utf8')
    ) as { dependencies?: Record<string, string> };
    const memoryPackage = JSON.parse(
      await readFile(path.join(workspaceRoot, 'packages/memory/package.json'), 'utf8')
    ) as { exports?: Record<string, string> };

    expect(sessionHostSource).not.toContain('../../memory/src/');
    expect(runtimeCorePackage.dependencies?.['@miumiu/memory']).toBeDefined();
    expect(memoryPackage.exports).toMatchObject({
      './audit': './src/audit.ts',
      './extractor': './src/extractor.ts',
      './judge': './src/judge.ts',
      './retriever': './src/retriever.ts'
    });
  });
});
