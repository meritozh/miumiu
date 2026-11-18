use crate::EffectClass;

pub const MEMORY_EXPOSURE_SCHEMA_VERSION: u32 = 1;
pub const MAX_MEMORY_EXPOSURE_FIELDS: usize = 32;
pub const MAX_MEMORY_EXPOSURE_BYTES: usize = 8 * 1024;
pub const MAX_MEMORY_EXPOSURE_POINTER_BYTES: usize = 256;

/// Exact, replayable allowlist for values a tool permits Dream/Lawyer to see.
///
/// Fields are RFC 6901 JSON Pointers evaluated independently against the
/// invocation arguments, successful result, and structured error value. An
/// empty list exposes no values. The projection layer applies an additional
/// sensitivity filter; an allowlist is permission, never a guarantee that a
/// value will cross the provider boundary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MemoryExposureContract {
    schema_version: u32,
    argument_fields: Vec<String>,
    result_fields: Vec<String>,
    error_fields: Vec<String>,
    max_bytes: usize,
}

impl MemoryExposureContract {
    pub fn none() -> Self {
        Self {
            schema_version: MEMORY_EXPOSURE_SCHEMA_VERSION,
            argument_fields: Vec::new(),
            result_fields: Vec::new(),
            error_fields: Vec::new(),
            max_bytes: MAX_MEMORY_EXPOSURE_BYTES,
        }
    }

    pub fn json_pointers(
        argument_fields: Vec<String>,
        result_fields: Vec<String>,
        error_fields: Vec<String>,
        max_bytes: usize,
    ) -> anyhow::Result<Self> {
        let contract = Self {
            schema_version: MEMORY_EXPOSURE_SCHEMA_VERSION,
            argument_fields,
            result_fields,
            error_fields,
            max_bytes,
        };
        contract.validate()?;
        Ok(contract)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.schema_version == MEMORY_EXPOSURE_SCHEMA_VERSION,
            "unsupported memory exposure schema version"
        );
        anyhow::ensure!(
            self.max_bytes > 0 && self.max_bytes <= MAX_MEMORY_EXPOSURE_BYTES,
            "memory exposure byte bound must be in 1..={MAX_MEMORY_EXPOSURE_BYTES}"
        );
        let field_count =
            self.argument_fields.len() + self.result_fields.len() + self.error_fields.len();
        anyhow::ensure!(
            field_count <= MAX_MEMORY_EXPOSURE_FIELDS,
            "memory exposure cannot allow more than {MAX_MEMORY_EXPOSURE_FIELDS} fields"
        );
        validate_json_pointers(&self.argument_fields, "argument")?;
        validate_json_pointers(&self.result_fields, "result")?;
        validate_json_pointers(&self.error_fields, "error")?;
        Ok(())
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn argument_fields(&self) -> &[String] {
        &self.argument_fields
    }

    pub fn result_fields(&self) -> &[String] {
        &self.result_fields
    }

    pub fn error_fields(&self) -> &[String] {
        &self.error_fields
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

impl Default for MemoryExposureContract {
    fn default() -> Self {
        Self::none()
    }
}

fn validate_json_pointers(pointers: &[String], label: &str) -> anyhow::Result<()> {
    let mut unique = std::collections::BTreeSet::new();
    let mut total_bytes = 0_usize;
    for pointer in pointers {
        anyhow::ensure!(
            !pointer.is_empty() && pointer.starts_with('/'),
            "memory exposure {label} field must be a non-root JSON Pointer"
        );
        anyhow::ensure!(
            pointer.len() <= MAX_MEMORY_EXPOSURE_POINTER_BYTES,
            "memory exposure {label} JSON Pointer exceeds {MAX_MEMORY_EXPOSURE_POINTER_BYTES} bytes"
        );
        total_bytes = total_bytes.saturating_add(pointer.len());
        anyhow::ensure!(
            total_bytes <= MAX_MEMORY_EXPOSURE_BYTES,
            "memory exposure {label} JSON Pointers exceed {MAX_MEMORY_EXPOSURE_BYTES} bytes"
        );
        let bytes = pointer.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'~' {
                anyhow::ensure!(
                    index + 1 < bytes.len() && matches!(bytes[index + 1], b'0' | b'1'),
                    "memory exposure {label} field contains an invalid JSON Pointer escape"
                );
                index += 2;
            } else {
                index += 1;
            }
        }
        anyhow::ensure!(
            unique.insert(pointer),
            "memory exposure {label} fields contain a duplicate JSON Pointer"
        );
    }
    Ok(())
}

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
    // Only used to interpret receipts/child manifests written before roles existed.
    pub fn legacy(name: &str) -> Self {
        match name {
            "context" | "read_file" | "web_search" | "web_fetch" | "project_list"
            | "project_read" => Self::Source,
            "work_graph" | "delegate" => Self::ChildExecution,
            "project_edit" | "project_write" | "shell" => Self::ExternalWrite,
            "code_evidence" | "work_save_artifact" | "work_report" | "work_request_input" => {
                Self::Local
            }
            _ => Self::Unknown,
        }
    }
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
    pub supports_reconciliation: bool,
    pub supports_compensation: bool,
}

impl ToolEffectContract {
    pub const fn new(effect_class: EffectClass) -> Self {
        Self {
            effect_class,
            concurrent_read: false,
            cooperative_cancel: false,
            max_duration_ms: None,
            work_role: None,
            supports_idempotency_key: false,
            supports_reconciliation: false,
            supports_compensation: false,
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

    pub const fn with_reconciliation_support(mut self) -> Self {
        self.supports_reconciliation = true;
        self
    }

    pub const fn with_compensation_support(mut self) -> Self {
        self.supports_compensation = true;
        self
    }

    pub const fn is_automatic_retry_safe(self) -> bool {
        !matches!(self.effect_class, EffectClass::NonIdempotentWrite)
    }

    /// Whether a graph node's declaration is at least as conservative as the
    /// tool's actual contract. A caller may deliberately over-declare risk
    /// (for example, treating an unknown legacy tool as non-idempotent), but
    /// it must never under-declare it.
    pub const fn accepts_graph_declaration(self, declared: EffectClass) -> bool {
        effect_risk(declared) >= effect_risk(self.effect_class)
    }
}

const fn effect_risk(effect_class: EffectClass) -> u8 {
    match effect_class {
        EffectClass::Pure => 0,
        EffectClass::ReadOnly => 1,
        EffectClass::IdempotentWrite => 2,
        EffectClass::NonIdempotentWrite => 3,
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
