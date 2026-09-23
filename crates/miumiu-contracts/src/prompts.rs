//! Prompt-segment contracts: digest-only DTOs shared across crates.
//!
//! This module intentionally contains only pure DTOs — no prompt rendering,
//! no segment assembly, no content. It lets crates that must not depend on
//! `plugin-prompts` (e.g. `plugin-context`, `plugin-runs`) reference segment
//! identity (kind + content digest) without pulling in the prompt-runtime
//! implementation.

use serde::{Deserialize, Serialize};

/// Digest-only view of a prompt segment. Pure DTO — no content, no behavior.
///
/// Used by the shadow planner, metrics, and run records to reference segments
/// without pulling in plugin-prompts' implementation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentDigestView {
    /// Segment kind as string (e.g. "system", "tool_definitions", "user_input",
    /// or working-context section names like "goal", "constraints").
    pub kind: String,
    /// blake3(content) of the segment.
    pub digest: [u8; 32],
}
