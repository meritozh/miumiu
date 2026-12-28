//! Live context and output budgets for a frozen model binding.

/// A conservative byte-based estimate, with extra framing and safety space.
pub struct WindowBudget {
    pub input_tokens: usize,
    pub output_tokens: usize,
}

impl WindowBudget {
    pub fn resolve(context: u32, input: Option<u32>, output: u32) -> anyhow::Result<Self> {
        let context = context as usize;
        anyhow::ensure!(
            context >= 2048,
            "context budget must be at least 2048 tokens"
        );
        let output_tokens = if output == 0 { 4096 } else { output as usize }
            .min(4096)
            .min(context / 4);
        let input_tokens = context
            .saturating_sub(output_tokens + context / 10)
            .min(input.filter(|n| *n > 0).map_or(usize::MAX, |n| n as usize));
        anyhow::ensure!(input_tokens >= 1024, "model input budget is too small");
        Ok(Self {
            input_tokens,
            output_tokens,
        })
    }
}
