use crate::{EffectClass, FeatureId};

/// What asking the owner before a tool's effect would be about, declared
/// where the tool is registered. A tool whose effect is `Pure` or `ReadOnly`
/// never asks, whatever its class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalClass {
    /// Edits files inside the workspace.
    WorkspaceEdit,
    /// Starts a child call that gates its own effects.
    Child,
    /// Writes only what MiuMiu itself records.
    Internal,
    /// Requires explicit Owner consent even in full access mode.
    Explicit,
    /// Anything else: a command, a script, a tool from outside. The most
    /// common case and the default.
    #[default]
    Command,
}

/// Explicit external-effect contract for a tool.
///
/// The effect class determines whether a failed dispatch leaves its
/// effects uncertain. Handlers declare concurrency and cancellation
/// capabilities separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToolEffectContract {
    pub effect_class: EffectClass,
    pub approval: ApprovalClass,
    /// The tool must not be offered or dispatched while planning, even
    /// when its effect would otherwise run without asking.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub plan_hidden: bool,
    /// Opt-in for independent reads which may overlap other declared reads.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub concurrent_read: bool,
    /// The handler actively observes an in-flight stop and drains the operation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cooperative_cancel: bool,
    /// Maximum physical execution timeout enforced by the handler.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
}

impl ToolEffectContract {
    pub const fn new(effect_class: EffectClass) -> Self {
        Self {
            effect_class,
            approval: ApprovalClass::Command,
            plan_hidden: false,
            concurrent_read: false,
            cooperative_cancel: false,
            max_duration_ms: None,
        }
    }

    pub const fn pure() -> Self {
        Self::new(EffectClass::Pure)
    }

    pub const fn read_only() -> Self {
        Self::new(EffectClass::ReadOnly)
    }

    pub const fn idempotent_write() -> Self {
        Self::new(EffectClass::IdempotentWrite)
    }

    pub const fn non_idempotent_write() -> Self {
        Self::new(EffectClass::NonIdempotentWrite)
    }

    pub const fn with_approval(mut self, approval: ApprovalClass) -> Self {
        self.approval = approval;
        self
    }

    pub const fn with_plan_hidden(mut self) -> Self {
        self.plan_hidden = true;
        self
    }

    pub const fn with_cooperative_timeout(mut self, max_duration_ms: u64) -> Self {
        self.cooperative_cancel = true;
        self.max_duration_ms = Some(max_duration_ms);
        self
    }

    pub const fn with_concurrent_reads(mut self) -> Self {
        self.concurrent_read =
            matches!(self.effect_class, EffectClass::Pure | EffectClass::ReadOnly);
        self
    }

    pub const fn can_overlap_read(self) -> bool {
        self.concurrent_read
            && matches!(self.effect_class, EffectClass::Pure | EffectClass::ReadOnly)
    }
}

/// Missing effect metadata must fail safe. Dynamic/third-party integrations
/// are treated as arbitrary writes until they declare a narrower contract.
impl Default for ToolEffectContract {
    fn default() -> Self {
        Self::non_idempotent_write()
    }
}

/// Durable result of one tool attempt, classified at the execution boundary.
///
/// Failure variants distinguish calls rejected before a handler ran from calls
/// whose external effect is either proven absent or cannot be known safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolOutcome {
    Succeeded,
    RejectedBeforeDispatch,
    FailedNoEffect,
    EffectUnknown,
}

impl ToolOutcome {
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Succeeded)
    }

    pub const fn dispatched_failure(effect: ToolEffectContract) -> Self {
        match effect.effect_class {
            EffectClass::Pure | EffectClass::ReadOnly => Self::FailedNoEffect,
            EffectClass::IdempotentWrite | EffectClass::NonIdempotentWrite => Self::EffectUnknown,
        }
    }
}

/// A single tool: schema, owning feature, effect metadata, and handler.
///
/// Agent scopes determine which feature contributions are visible, so
/// execution has no separate permission lookup.
#[derive(Clone)]
pub struct Tool<H> {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// JSON Schema for the successful handler value, included in the
    /// tool contract digest of a model request.
    pub output_schema: serde_json::Value,
    pub feature: FeatureId,
    pub effect: ToolEffectContract,
    /// Whether the memory distiller may learn knowledge from this tool's
    /// results. Off unless the tool says so; only reading the public web does.
    pub distillable: bool,
    pub handler: H,
}

impl<H> std::fmt::Debug for Tool<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("output_schema", &self.output_schema)
            .field("feature", &self.feature)
            .field("effect", &self.effect)
            .field("distillable", &self.distillable)
            .finish()
    }
}
