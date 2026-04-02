import { describe, expect, it } from 'vitest';
import { normalizeSlashInput } from '../src/slashCommandRouter.js';

describe('normalizeSlashInput', () => {
  it('converts a skill command into a daemon request envelope', () => {
    expect(normalizeSlashInput('/brainstorming memory layer')).toEqual({
      kind: 'skill',
      name: 'brainstorming',
      args: ['memory', 'layer'],
    });
  });

  it('treats plain text as chat input', () => {
    expect(normalizeSlashInput('hello')).toEqual({
      kind: 'chat',
      text: 'hello',
    });
  });
});
