//! Dynamic context injection: values that change each turn (current time,
//! workspace, etc.) are prepended to the user's message so the model always
//! has up-to-date situational awareness.
//!
//! Each provider implements `DynamicContextProvider` and returns a short,
//! human-readable string. All providers are composed into a single context
//! block that's prepended to the user's input before it reaches the model.

use std::sync::Arc;

/// A provider of per-turn dynamic context.
pub trait DynamicContextProvider: Send + Sync {
    /// A short label for this context (e.g. "Current time").
    fn label(&self) -> &str;
    /// Generate the context value for this turn.
    fn generate(&self) -> String;
}

/// Current date and time in the local timezone.
pub struct CurrentTimeProvider;

impl DynamicContextProvider for CurrentTimeProvider {
    fn label(&self) -> &str {
        "Current time"
    }

    fn generate(&self) -> String {
        let now = chrono::Local::now();
        now.format("%Y-%m-%d %H:%M:%S %Z").to_string()
    }
}

/// The workspace root directory the agent is operating in.
pub struct WorkspaceProvider {
    path: String,
}

impl WorkspaceProvider {
    pub fn new(path: String) -> Self {
        Self { path }
    }
}

impl DynamicContextProvider for WorkspaceProvider {
    fn label(&self) -> &str {
        "Workspace"
    }

    fn generate(&self) -> String {
        self.path.clone()
    }
}

/// Holds a set of dynamic context providers and composes their output.
pub struct DynamicContext {
    providers: Vec<Box<dyn DynamicContextProvider>>,
}

impl DynamicContext {
    /// Create a new empty context set.
    pub fn empty() -> Self {
        Self {
            providers: Vec::new(),
        }
    }

    /// Create the default context set (current time + workspace).
    pub fn with_defaults(workspace: String) -> Self {
        let mut ctx = Self::empty();
        ctx.add(Box::new(CurrentTimeProvider));
        if !workspace.is_empty() {
            ctx.add(Box::new(WorkspaceProvider::new(workspace)));
        }
        ctx
    }

    /// Add a provider.
    pub fn add(&mut self, provider: Box<dyn DynamicContextProvider>) {
        self.providers.push(provider);
    }

    /// Whether there are any providers configured.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Generate the full dynamic context block. Returns an empty string if
    /// there are no providers.
    pub fn render(&self) -> String {
        if self.providers.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = self
            .providers
            .iter()
            .map(|p| format!("- {}: {}", p.label(), p.generate()))
            .collect();
        format!("Context:\n{}\n", lines.join("\n"))
    }
}

/// Convenience: render the dynamic context as a text prefix to prepend to the
/// user's input. Returns an empty string if no context is available.
pub fn render_context_prefix(ctx: Option<&DynamicContext>) -> String {
    match ctx {
        Some(c) => c.render(),
        None => String::new(),
    }
}

/// Shared dynamic context handle.
pub type SharedDynamicContext = Arc<DynamicContext>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_context_renders_empty() {
        let ctx = DynamicContext::empty();
        assert!(ctx.render().is_empty());
    }

    #[test]
    fn current_time_producer_returns_nonempty() {
        let p = CurrentTimeProvider;
        assert!(!p.generate().is_empty());
        assert_eq!(p.label(), "Current time");
    }

    #[test]
    fn workspace_producer_returns_path() {
        let p = WorkspaceProvider::new("/home/user/project".into());
        assert_eq!(p.generate(), "/home/user/project");
        assert_eq!(p.label(), "Workspace");
    }

    #[test]
    fn with_defaults_renders_context_block() {
        let ctx = DynamicContext::with_defaults("/workspace".into());
        let rendered = ctx.render();
        assert!(rendered.contains("Current time"));
        assert!(rendered.contains("Workspace"));
        assert!(rendered.contains("/workspace"));
        assert!(rendered.starts_with("Context:"));
    }

    #[test]
    fn with_defaults_empty_workspace_skips_it() {
        let ctx = DynamicContext::with_defaults(String::new());
        let rendered = ctx.render();
        assert!(rendered.contains("Current time"));
        assert!(!rendered.contains("Workspace"));
    }

    struct StaticProvider {
        label: &'static str,
        value: &'static str,
    }

    impl DynamicContextProvider for StaticProvider {
        fn label(&self) -> &str {
            self.label
        }
        fn generate(&self) -> String {
            self.value.to_string()
        }
    }

    #[test]
    fn custom_provider_is_included() {
        let mut ctx = DynamicContext::empty();
        ctx.add(Box::new(StaticProvider {
            label: "Mood",
            value: "curious",
        }));
        let rendered = ctx.render();
        assert!(rendered.contains("Mood: curious"));
    }

    #[test]
    fn render_context_prefix_none_returns_empty() {
        assert!(render_context_prefix(None).is_empty());
    }
}
