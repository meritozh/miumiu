use crate::EffectClass;

/// Persisted with a work-scoped tool's effect contract. This describes effects
/// for delegation and restart; possession of a role by itself grants nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkToolRole {
    Local,
    Source,
    ChildExecution,
    ExternalWrite,
    #[serde(other)]
    Unknown,
}
impl WorkToolRole {
    pub fn delegatable(self) -> bool {
        matches!(self, Self::Source | Self::ExternalWrite)
    }
}

/// What asking the owner before a tool's effect would be about, declared
/// where the tool is registered. A tool whose effect is `Pure` or `ReadOnly`
/// never asks, whatever its class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalClass {
    /// Edits files inside the workspace.
    WorkspaceEdit,
    /// Starts a child call or a graph, which gate their own effects.
    Child,
    /// Writes only what MiuMiu itself records.
    Internal,
    /// Anything else: a command, a script, a tool from outside. The most
    /// conservative, so the default.
    #[default]
    Command,
}

/// Explicit external-effect contract for a tool.
///
/// `effect_class` controls retry safety. The capability flags describe which
/// recovery operations the handler actually understands; they must not be
/// inferred from the tool name or permission tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToolEffectContract {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_role: Option<WorkToolRole>,
    pub effect_class: EffectClass,
    pub approval: ApprovalClass,
    /// Opt-in for independent reads which may overlap other declared reads.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub concurrent_read: bool,
    /// The handler actively observes an in-flight stop and drains the operation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cooperative_cancel: bool,
    /// Maximum physical execution timeout enforced by the handler.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
    pub supports_idempotency_key: bool,
}

impl ToolEffectContract {
    pub const fn new(effect_class: EffectClass) -> Self {
        Self {
            effect_class,
            approval: ApprovalClass::Command,
            concurrent_read: false,
            cooperative_cancel: false,
            max_duration_ms: None,
            work_role: None,
            supports_idempotency_key: false,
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

    pub const fn with_idempotency_key_support(mut self) -> Self {
        self.supports_idempotency_key = true;
        self
    }

    /// Whether a graph node's declaration is at least as conservative as the
    /// tool's actual contract. A caller may deliberately over-declare risk
    /// (for example, treating an unknown legacy tool as non-idempotent), but
    /// it must never under-declare it.
    pub const fn accepts_graph_declaration(self, declared: EffectClass) -> bool {
        declared.risk() >= self.effect_class.risk()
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
