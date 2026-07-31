use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, Tool, ToolEffectContract, ToolHandler};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPackage {
    pub id: String,
    pub name: String,
    pub description: String,
    pub root_path: String,
    pub skill_md_path: String,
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
    let metadata = parse_frontmatter(&raw);
    let id = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    let name = metadata.get("name").cloned().unwrap_or_else(|| id.clone());
    let description = metadata.get("description").cloned().unwrap_or_default();
    let scripts = load_scripts(root);

    Ok(SkillPackage {
        id,
        name,
        description,
        root_path: root.to_string_lossy().to_string(),
        skill_md_path: skill_md_path.to_string_lossy().to_string(),
        scripts,
    })
}

fn parse_frontmatter(raw: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut lines = raw.lines();
    if lines.next() != Some("---") {
        return map;
    }

    for line in lines {
        if line == "---" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            map.insert(
                key.trim().to_string(),
                value.trim().trim_matches('"').to_string(),
            );
        }
    }
    map
}

fn load_scripts(root: &Path) -> Vec<SkillScript> {
    let scripts_dir = root.join("scripts");
    let Ok(entries) = std::fs::read_dir(scripts_dir) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let name = path.file_stem()?.to_str()?.to_string();
            Some(SkillScript {
                name,
                executable: is_executable(&path),
                path: path.to_string_lossy().to_string(),
            })
        })
        .collect()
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

pub fn register_skill_tools(packages: &[SkillPackage], registry: &mut ToolRegistry) {
    for package in packages {
        for script in package.scripts.iter().filter(|script| script.executable) {
            let tool_name = format!("skill:{}:{}", package.id, script.name);
            registry.register(Tool {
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
                required_tickets: vec!["carrier".to_string()],
                allowed_agent_types: vec![AgentKind::Main, AgentKind::Subagent],
                effect: ToolEffectContract::non_idempotent_write(),
                handler: Arc::new(SkillScriptHandler {
                    script_path: script.path.clone(),
                    root_path: package.root_path.clone(),
                }),
            });
        }
    }
}

struct SkillScriptHandler {
    script_path: String,
    root_path: String,
}

/// Maximum wall-clock seconds a skill script subprocess may run before
/// being timed out.
const SKILL_SCRIPT_TIMEOUT_SECS: u64 = 120;

#[async_trait::async_trait]
impl ToolHandler for SkillScriptHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &crate::tools::types::ToolInvocationContext,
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

        // Bound subprocess execution time so a hung skill script can't
        // pin a tool call (and the agent turn) forever.
        let subprocess = tokio::process::Command::new(&self.script_path)
            .args(args)
            .current_dir(&self.root_path)
            .env_clear()
            .output();
        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(SKILL_SCRIPT_TIMEOUT_SECS),
            subprocess,
        )
        .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => anyhow::bail!("skill script execution failed: {e}"),
            Err(_) => anyhow::bail!(
                "skill script timed out after {}s",
                SKILL_SCRIPT_TIMEOUT_SECS
            ),
        };

        Ok(serde_json::json!({
            "status": output.status.code(),
            "success": output.status.success(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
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
