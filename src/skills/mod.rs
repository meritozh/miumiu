use anyhow::{bail, Context};
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use miumiu_core::profiles::{FeatureId, EXTENSION_SKILLS};
use std::collections::HashMap;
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

/// Make activation keys unique after every skill source has been merged.
/// Agent Plugin loading already isolates duplicate installed instances; this
/// final pass also covers collisions with legacy `skills.roots` packages.
pub fn disambiguate_skill_invocations(packages: &mut [SkillPackage]) {
    let mut counts = HashMap::<String, usize>::new();
    for package in packages.iter() {
        *counts.entry(package.invocation_name.clone()).or_default() += 1;
    }
    for package in packages {
        if counts
            .get(&package.invocation_name)
            .copied()
            .unwrap_or_default()
            > 1
        {
            let stable_id = package.id.split('.').next().unwrap_or(&package.id);
            package.invocation_name = format!(
                "{}@{}",
                package.invocation_name,
                &stable_id[..stable_id.len().min(8)]
            );
        }
    }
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
    let (scripts, _) = scan_scripts(root, None);

    Ok(SkillPackage {
        id,
        invocation_name: name.clone(),
        name,
        description,
        root_path: root.to_string_lossy().to_string(),
        skill_md_path: skill_md_path.to_string_lossy().to_string(),
        boundary_root: None,
        scripts,
    })
}

/// Load one Agent Skills package with the strict validation and containment
/// required when the package comes from an Agent Plugin.
pub fn load_agent_plugin_skill(
    root: &Path,
    plugin_root: &Path,
    plugin_name: &str,
    instance_id: &str,
) -> anyhow::Result<(SkillPackage, Vec<String>)> {
    let root = std::fs::canonicalize(root)
        .with_context(|| format!("failed to resolve skill directory {}", root.display()))?;
    if !root.starts_with(plugin_root) || !root.is_dir() {
        bail!("skill directory does not resolve inside the plugin root");
    }

    let skill_md_path = std::fs::canonicalize(root.join("SKILL.md"))
        .with_context(|| format!("failed to resolve {}", root.join("SKILL.md").display()))?;
    if !skill_md_path.starts_with(plugin_root) || !skill_md_path.is_file() {
        bail!("SKILL.md does not resolve to a regular file inside the plugin root");
    }

    let raw = std::fs::read_to_string(&skill_md_path)?;
    let metadata = parse_agent_skill_frontmatter(&raw)?;
    let directory_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .context("skill directory name is not valid UTF-8")?;
    if metadata.name != directory_name {
        bail!(
            "Agent Skill name `{}` must match parent directory `{directory_name}`",
            metadata.name
        );
    }

    let (scripts, diagnostics) = scan_scripts(&root, Some(plugin_root));
    Ok((
        SkillPackage {
            id: format!("{instance_id}.{}", metadata.name),
            invocation_name: format!("{plugin_name}:{}", metadata.name),
            name: metadata.name,
            description: metadata.description,
            root_path: root.to_string_lossy().to_string(),
            skill_md_path: skill_md_path.to_string_lossy().to_string(),
            boundary_root: Some(plugin_root.to_string_lossy().to_string()),
            scripts,
        },
        diagnostics,
    ))
}

struct AgentSkillMetadata {
    name: String,
    description: String,
}

#[derive(serde::Deserialize)]
struct RawSkillFrontmatter {
    name: String,
    description: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    compatibility: Option<String>,
    #[serde(default, rename = "allowed-tools")]
    _allowed_tools: Option<String>,
    #[serde(default)]
    _metadata: Option<HashMap<String, String>>,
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

fn parse_agent_skill_frontmatter(raw: &str) -> anyhow::Result<AgentSkillMetadata> {
    let fm_text = split_frontmatter(raw)?;
    let fm: RawSkillFrontmatter =
        serde_yaml::from_str(&fm_text).context("invalid SKILL.md YAML frontmatter")?;
    validate_agent_skill_name(&fm.name)?;
    if !(1..=1024).contains(&fm.description.chars().count()) {
        bail!("Agent Skill `description` must contain 1-1024 characters");
    }
    if let Some(compatibility) = &fm.compatibility {
        if !(1..=500).contains(&compatibility.chars().count()) {
            bail!("Agent Skill `compatibility` must contain 1-500 characters");
        }
    }
    let _ = &fm.license;
    Ok(AgentSkillMetadata {
        name: fm.name,
        description: fm.description,
    })
}

fn validate_agent_skill_name(name: &str) -> anyhow::Result<()> {
    let len = name.chars().count();
    if !(1..=64).contains(&len)
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        bail!(
            "Agent Skill `name` must be 1-64 lowercase ASCII letters, digits, or hyphens without edge or repeated hyphens"
        );
    }
    Ok(())
}

fn scan_scripts(root: &Path, plugin_root: Option<&Path>) -> (Vec<SkillScript>, Vec<String>) {
    let scripts_path = root.join("scripts");
    if plugin_root.is_some() {
        match std::fs::symlink_metadata(&scripts_path) {
            Ok(meta) if !meta.is_dir() && !meta.file_type().is_symlink() => {
                return (Vec::new(), vec!["scripts does not resolve to a directory".into()]);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
            Err(error) => return (Vec::new(), vec![error.to_string()]),
        }
    }
    let scripts_dir = match plugin_root {
        Some(boundary) => match std::fs::canonicalize(&scripts_path) {
            Ok(path) if path.starts_with(boundary) && path.is_dir() => path,
            Ok(_) => {
                return (
                    Vec::new(),
                    vec!["scripts directory resolves outside the plugin root".into()],
                );
            }
            Err(error) => return (Vec::new(), vec![error.to_string()]),
        },
        None => scripts_path,
    };
    let entries = match std::fs::read_dir(&scripts_dir) {
        Ok(entries) => entries,
        Err(error) => {
            return if plugin_root.is_some() {
                (Vec::new(), vec![error.to_string()])
            } else {
                (Vec::new(), Vec::new())
            };
        }
    };
    let mut scripts = Vec::new();
    let mut diagnostics = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            if let Err(error) = entry {
                if plugin_root.is_some() {
                    diagnostics.push(error.to_string());
                }
            }
            continue;
        };
        let source_path = entry.path();
        let path = match plugin_root {
            Some(boundary) => match std::fs::canonicalize(&source_path) {
                Ok(path) if path.starts_with(boundary) && path.is_file() => path,
                Ok(_) => {
                    diagnostics.push(format!(
                        "script {} does not resolve to a regular file inside the plugin root",
                        source_path.display()
                    ));
                    continue;
                }
                Err(error) => {
                    diagnostics.push(format!("{}: {error}", source_path.display()));
                    continue;
                }
            },
            None if source_path.is_file() => source_path,
            None => continue,
        };
        let Some(name) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .map(ToString::to_string)
        else {
            if plugin_root.is_some() {
                diagnostics.push(format!("script name is not valid UTF-8: {}", path.display()));
            }
            continue;
        };
        scripts.push(SkillScript {
            name,
            executable: is_executable(&path),
            path: path.to_string_lossy().to_string(),
        });
    }
    scripts.sort_by(|left, right| left.name.cmp(&right.name));
    (scripts, diagnostics)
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
                handler: Arc::new(SkillScriptHandler {
                    script_path: script.path.clone(),
                    root_path: package.root_path.clone(),
                    boundary_root: package.boundary_root.clone(),
                }),
            });
        }
    }
    registrations
}

struct SkillScriptHandler {
    script_path: String,
    root_path: String,
    boundary_root: Option<String>,
}

/// Maximum wall-clock seconds a skill script subprocess may run before
/// being timed out.
const SKILL_SCRIPT_TIMEOUT_SECS: u64 = 120;

#[async_trait::async_trait]
impl ToolHandler for SkillScriptHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &ToolInvocationContext,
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

        let (script_path, working_directory) = if let Some(boundary_root) = &self.boundary_root {
            let boundary =
                revalidate_loaded_directory(boundary_root, boundary_root, "plugin root")?;
            let working_directory =
                revalidate_loaded_directory(&self.root_path, &boundary, "skill directory")?;
            let script_path = std::fs::canonicalize(&self.script_path)
                .with_context(|| format!("failed to resolve skill script {}", self.script_path))?;
            if !script_path.starts_with(&boundary) || !script_path.is_file() {
                bail!("skill script no longer resolves inside its loaded plugin root");
            }
            (script_path, working_directory)
        } else {
            (
                PathBuf::from(&self.script_path),
                PathBuf::from(&self.root_path),
            )
        };

        // Bound subprocess execution time so a hung skill script can't
        // pin a tool call (and the agent turn) forever.
        let subprocess = tokio::process::Command::new(&script_path)
            .args(args)
            .current_dir(&working_directory)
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

pub(crate) fn revalidate_loaded_directory(
    original: &str,
    boundary: impl AsRef<Path>,
    label: &str,
) -> anyhow::Result<PathBuf> {
    let original = Path::new(original);
    let metadata = std::fs::symlink_metadata(original)
        .with_context(|| format!("failed to revalidate loaded {label}"))?;
    let canonical = std::fs::canonicalize(original)
        .with_context(|| format!("failed to revalidate loaded {label}"))?;
    if !original.is_absolute()
        || !metadata.file_type().is_dir()
        || canonical != original
        || !canonical.starts_with(boundary)
    {
        bail!("loaded {label} no longer resolves inside its original plugin boundary");
    }
    Ok(canonical)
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

    #[test]
    fn merged_skill_sources_receive_unique_invocation_names() {
        let package = |id: &str| SkillPackage {
            id: id.to_string(),
            invocation_name: "same-plugin:deploy".to_string(),
            name: "deploy".to_string(),
            description: String::new(),
            root_path: String::new(),
            skill_md_path: String::new(),
            boundary_root: None,
            scripts: Vec::new(),
        };
        let mut packages = vec![package("legacy"), package("0123456789abcdef.deploy")];

        disambiguate_skill_invocations(&mut packages);

        assert_eq!(packages[0].invocation_name, "same-plugin:deploy@legacy");
        assert_eq!(packages[1].invocation_name, "same-plugin:deploy@01234567");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plugin_skill_revalidates_working_directory_before_spawn() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let plugin = temp.path().join("plugin");
        let skill = plugin.join("skills/demo");
        let shared = plugin.join("shared");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let script = shared.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let plugin = std::fs::canonicalize(plugin).unwrap();
        let skill_path = std::fs::canonicalize(&skill).unwrap();
        let script = std::fs::canonicalize(script).unwrap();

        std::fs::remove_dir(&skill).unwrap();
        symlink(&outside, &skill).unwrap();

        let handler = SkillScriptHandler {
            script_path: script.to_string_lossy().to_string(),
            root_path: skill_path.to_string_lossy().to_string(),
            boundary_root: Some(plugin.to_string_lossy().to_string()),
        };
        let error = handler
            .execute(
                &serde_json::json!({}),
                &ToolInvocationContext::global(&crate::features::FeatureSnapshot::default()),
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("skill directory"), "{error}");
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
