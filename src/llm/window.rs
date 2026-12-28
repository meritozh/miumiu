//! Catalog limits shared by model routing and context planning.

/// A conservative byte-based estimate, with extra framing and safety space.
/// Catalog limits constrain the explicit cap; unknown catalog data requires it.
pub struct WindowBudget {
    pub input_tokens: usize,
    pub output_tokens: usize,
    pub checkpoint_tokens: usize,
}

impl WindowBudget {
    pub fn resolve(
        context: u32,
        input: Option<u32>,
        output: u32,
        explicit: Option<usize>,
    ) -> anyhow::Result<Self> {
        let context = match (context, explicit) {
            (0, None) => anyhow::bail!(
                "model context limit is unknown; configure an explicit context budget"
            ),
            (0, Some(cap)) => cap,
            (known, Some(cap)) => (known as usize).min(cap),
            (known, None) => known as usize,
        };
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
            checkpoint_tokens: (context / 8).clamp(256, 1536),
        })
    }
}
