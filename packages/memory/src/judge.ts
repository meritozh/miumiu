export interface MemoryJudgeInput {
  content: string;
}

export interface MemoryJudgeOutput {
  importanceScore: number;
  coreIdentityScore: number;
  contradictionRisk: number;
}

const identitySignals = ['call the user', 'name the user', 'identity', 'soul'];

export function stubMemoryJudge(input: MemoryJudgeInput): MemoryJudgeOutput {
  const normalizedContent = input.content.toLowerCase();
  const looksIdentityLike = identitySignals.some((signal) => normalizedContent.includes(signal));

  if (looksIdentityLike) {
    return {
      importanceScore: 0.95,
      coreIdentityScore: 0.92,
      contradictionRisk: 0.05
    };
  }

  return {
    importanceScore: 0.65,
    coreIdentityScore: 0.35,
    contradictionRisk: 0.2
  };
}
