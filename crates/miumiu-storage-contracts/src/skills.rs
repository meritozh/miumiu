//! Skill package persistence records.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPackage {
    pub id: String,
    /// User-facing activation key. Legacy packages use their display name;
    /// Agent Plugin packages use `plugin-name:skill-name` (with a stable
    /// instance suffix only when needed to disambiguate duplicate installs).
    #[serde(default)]
    pub invocation_name: String,
    pub name: String,
    pub description: String,
    pub root_path: String,
    pub skill_md_path: String,
    /// Canonical package boundary for Agent Plugin skills. Legacy native
    /// skills have no portable package boundary and retain their old behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_root: Option<String>,
    pub scripts: Vec<SkillScript>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillScript {
    pub name: String,
    pub path: String,
    pub executable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoadDiagnostic {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoadReport {
    pub packages: Vec<SkillPackage>,
    pub diagnostics: Vec<SkillLoadDiagnostic>,
}
