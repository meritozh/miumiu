use anyhow::{bail, Context};
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use miumiu_core::profiles::{FeatureId, EXTENSION_SKILLS};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use miumiu_contracts::extensions::{
    SkillLoadDiagnostic, SkillLoadReport, SkillPackage, SkillScript,
};

pub fn load_skill_roots(roots: &[String]) -> SkillLoadReport {
    let mut report = SkillLoadReport::default();

    for root in roots {
        let path = PathBuf::from(root);
        if path.join("SKILL.md").exists() {
            match load_package(&path) {
                Ok(package) => report.packages.push(package),
                Err(error) => report.diagnostics.push(SkillLoadDiagnostic {
                    path: root.clone(),
                    error: error.to_string(),
                }),
            }
            continue;
        }

        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) => {
                report.diagnostics.push(SkillLoadDiagnostic {
                    path: root.clone(),
                    error: error.to_string(),
                });
                continue;
            }
        };

        for entry in entries.flatten() {
            let package_path = entry.path();
            if !package_path.join("SKILL.md").exists() {
                continue;
            }
            match load_package(&package_path) {
                Ok(package) => report.packages.push(package),
                Err(error) => report.diagnostics.push(SkillLoadDiagnostic {
                    path: package_path.to_string_lossy().to_string(),
                    error: error.to_string(),
                }),
            }
        }
    }

    report
}

fn load_package(root: &Path) -> anyhow::Result<SkillPackage> {
    let skill_md_path = root.join("SKILL.md");
    let raw = std::fs::read_to_string(&skill_md_path)?;
    let fm = parse_loose_frontmatter(&raw);
    let id = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    let name = fm.name.unwrap_or_else(|| id.clone());
    let description = fm.description.unwrap_or_default();
    let scripts = scan_scripts(root);

    Ok(SkillPackage {
        id,
        name,
        description,
        root_path: root.to_string_lossy().to_string(),
        skill_md_path: skill_md_path.to_string_lossy().to_string(),
        scripts,
    })
}

#[derive(Default, serde::Deserialize)]
struct LooseSkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
}

fn split_frontmatter(raw: &str) -> anyhow::Result<String> {
    let mut lines = raw.lines();
    anyhow::ensure!(
        lines.next().map(str::trim_end) == Some("---"),
        "SKILL.md must start with YAML frontmatter"
    );
    let mut frontmatter = Vec::new();
    for line in lines {
        if line.trim_end() == "---" {
            return Ok(frontmatter.join("\n"));
        }
        frontmatter.push(line);
    }
    bail!("SKILL.md YAML frontmatter is not closed")
}

fn parse_loose_frontmatter(raw: &str) -> LooseSkillFrontmatter {
    split_frontmatter(raw)
        .ok()
        .and_then(|fm| serde_yaml::from_str(&fm).ok())
        .unwrap_or_default()
}

fn scan_scripts(root: &Path) -> Vec<SkillScript> {
    let Ok(entries) = std::fs::read_dir(root.join("scripts")) else {
        return Vec::new();
    };
    let mut scripts: Vec<SkillScript> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter_map(|path| {
            let name = path.file_stem()?.to_str()?.to_string();
            Some(SkillScript {
                name,
                executable: is_executable(&path),
                path: path.to_string_lossy().to_string(),
            })
        })
        .collect();
    scripts.sort_by(|left, right| left.name.cmp(&right.name));
    scripts
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

pub fn script_tools(packages: &[SkillPackage]) -> Vec<Tool> {
    let mut registrations = Vec::new();
    for package in packages {
        for script in package.scripts.iter().filter(|script| script.executable) {
            let tool_name =
                crate::tools::registry::extension_tool_name("skill", &[&package.id, &script.name]);
            registrations.push(Tool {
                name: tool_name,
                description: format!("Run skill script {} from {}", script.name, package.name),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "args": {
                            "type": "array",
                            "items": { "type": "string" }
                        }
                    }
                }),
                output_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "status": { "type": ["integer", "null"] },
                        "success": { "type": "boolean" },
                        "stdout": { "type": "string" },
                        "stderr": { "type": "string" }
                    },
                    "required": ["status", "success", "stdout", "stderr"]
                }),
                feature: FeatureId::new(EXTENSION_SKILLS).expect("static feature id is valid"),
                effect: ToolEffectContract::non_idempotent_write(),
                memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
                distillable: false,
                handler: Arc::new(SkillScriptHandler {
                    script_path: PathBuf::from(&script.path),
                    root_path: PathBuf::from(&package.root_path),
                }),
            });
        }
    }
    registrations
}

struct SkillScriptHandler {
    script_path: PathBuf,
    root_path: PathBuf,
}

/// Maximum wall-clock seconds a skill script subprocess may run before
/// being timed out.
const SKILL_SCRIPT_TIMEOUT_SECS: u64 = 120;

#[async_trait::async_trait]
impl ToolHandler for SkillScriptHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let args = input
            .get("args")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        // The script runs in its own process group with a cleared environment; a
        // timeout or a stopped turn kills the whole group, and output is bounded.
        let output = crate::tools::process::run_program(
            crate::tools::process::Program::Isolated { path: &self.script_path, args: &args },
            &self.root_path,
            std::time::Duration::from_secs(SKILL_SCRIPT_TIMEOUT_SECS),
            || context.stopped(),
        )
        .await
        .context("skill script execution failed")?;

        Ok(serde_json::json!({
            "status": output["exit_code"],
            "success": output["success"],
            "stdout": output["stdout"],
            "stderr": output["stderr"],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_skill_package_from_root() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("demo");
        std::fs::create_dir_all(skill_dir.join("scripts")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: Demo\ndescription: Demo skill\n---\nbody",
        )
        .unwrap();
        std::fs::write(skill_dir.join("scripts").join("run.sh"), "#!/bin/sh\n").unwrap();

        let report = load_skill_roots(&[tmp.path().to_string_lossy().to_string()]);
        assert_eq!(report.packages.len(), 1);
        assert_eq!(report.packages[0].name, "Demo");
        assert_eq!(report.packages[0].scripts.len(), 1);
    }
}

use crate::features::FeatureScopeId;
use crate::tools::registry::{ToolRegistration, ToolRegistry};
pub fn register_skill_tools(
    packages: &[SkillPackage],
    registry: &ToolRegistry,
    scope: FeatureScopeId,
) -> anyhow::Result<Vec<ToolRegistration>> {
    script_tools(packages)
        .into_iter()
        .map(|t| registry.register_scoped(scope, t))
        .collect()
}
