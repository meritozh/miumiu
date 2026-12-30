use anyhow::Context;
use crate::tools::confinement::Access;
use crate::tools::process::{Invocation, Program};
use crate::tools::sandbox::Sandbox;
use crate::tools::types::{NoToolEffect, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use miumiu_core::capabilities::{
    CatalogListing, RejectedSkill, ScriptRow, ScriptState, SkillRejectReason, SkillRow,
    SkillsCapability, ToolState, ToolTable,
};
use miumiu_core::profiles::{FeatureId, EXTENSION_SKILLS};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use miumiu_core::extensions::{
    SkillLoadDiagnostic, SkillLoadReport, SkillPackage, SkillScript,
};

pub fn load_skill_roots(roots: &[String]) -> SkillLoadReport {
    load_with_instructions(roots).0
}

pub(crate) fn load_with_instructions(roots: &[String]) -> (SkillLoadReport, SkillRead) {
    let mut report = SkillLoadReport::default();
    let mut instructions = SkillRead(BTreeMap::new());
    let mut load = |root: &Path| -> anyhow::Result<()> {
        let (package, body) = load_package(root)?;
        anyhow::ensure!(!instructions.0.contains_key(&package.name), "duplicate skill name");
        instructions.0.insert(package.name.clone(), body);
        report.packages.push(package);
        Ok(())
    };

    for root in roots {
        let path = PathBuf::from(root);
        if path.join("SKILL.md").exists() {
            if let Err(error) = load(&path) {
                report.diagnostics.push(SkillLoadDiagnostic {
                    path: root.clone(),
                    error: error.to_string(),
                });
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

        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for package_path in paths {
            if !package_path.join("SKILL.md").exists() {
                continue;
            }
            if let Err(error) = load(&package_path) {
                report.diagnostics.push(SkillLoadDiagnostic {
                    path: package_path.to_string_lossy().to_string(),
                    error: error.to_string(),
                });
            }
        }
    }

    (report, instructions)
}

const MAX_SKILL_BYTES: usize = 64 * 1024;

fn load_package(root: &Path) -> anyhow::Result<(SkillPackage, String)> {
    let skill_md_path = root.join("SKILL.md");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&skill_md_path)?;
    anyhow::ensure!(file.metadata()?.is_file(), "expected a regular SKILL.md");
    let mut raw = String::new();
    file.take(MAX_SKILL_BYTES as u64 + 1).read_to_string(&mut raw)?;
    anyhow::ensure!(raw.len() <= MAX_SKILL_BYTES, "SKILL.md exceeds 64 KiB");
    let (fm, body) = parse_loose_frontmatter(&raw);
    let id = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    let name = fm.name.unwrap_or_else(|| id.clone());
    anyhow::ensure!(
        !name.trim().is_empty() && !matches!(name.as_str(), "." | "..")
            && !name.contains(['/', '\\']) && !name.contains(char::is_control),
        "invalid skill name"
    );
    let description = fm.description.unwrap_or_default();
    let scripts = scan_scripts(root);

    let package = SkillPackage {
        id,
        name,
        description,
        root_path: root.to_string_lossy().to_string(),
        skill_md_path: skill_md_path.to_string_lossy().to_string(),
        scripts,
    };
    Ok((package, body.to_owned()))
}

#[derive(Default, serde::Deserialize)]
struct LooseSkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
}

fn parse_loose_frontmatter(raw: &str) -> (LooseSkillFrontmatter, &str) {
    let mut lines = raw.split_inclusive('\n');
    if let Some(first) = lines.next().filter(|line| line.trim_end() == "---") {
        let start = first.len();
        let mut offset = start;
        for line in lines {
            if line.trim_end() == "---" {
                let header = serde_yaml::from_str(&raw[start..offset]).unwrap_or_default();
                return (header, &raw[offset + line.len()..]);
            }
            offset += line.len();
        }
    }
    (LooseSkillFrontmatter::default(), raw)
}

const SKILL_READ_NAME: &str = "skill_read";

/// The catalog and the registered handlers come from one load at startup.
#[derive(Default)]
pub struct SkillCatalog {
    pub(crate) packages: Vec<SkillPackage>,
    diagnostics: Vec<SkillLoadDiagnostic>,
    confines_processes: bool,
}

impl SkillCatalog {
    pub(crate) fn new(report: SkillLoadReport, confines_processes: bool) -> Self {
        Self {
            packages: report.packages,
            diagnostics: report.diagnostics,
            confines_processes,
        }
    }

    /// Stop at the first entry that does not fit, even when a later one is shorter.
    fn listing(&self) -> (String, Vec<CatalogListing>) {
        const BUDGET_BYTES: usize = 4096;
        let mut text =
            format!("Available skills. Call {SKILL_READ_NAME}(name) for instructions before use.");
        let mut states = vec![CatalogListing::Omitted; self.packages.len()];
        for (package, state) in self.packages.iter().zip(&mut states) {
            let description = package
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let entry = format!("\n- {}: {}", package.name, description);
            let remaining = BUDGET_BYTES - text.len();
            if entry.len() <= remaining {
                text.push_str(&entry);
                *state = CatalogListing::Listed;
                continue;
            }
            if remaining >= package.name.len() + 8 {
                text.push_str(&entry[..entry.floor_char_boundary(remaining - 3)]);
                text.push('…');
                *state = CatalogListing::Truncated;
            }
            break;
        }
        (text, states)
    }

    pub(crate) fn guidance(&self) -> String {
        self.listing().0
    }

    pub fn capabilities(&self, table: &mut ToolTable, granted: bool) -> SkillsCapability {
        let instructions = if !granted {
            ToolState::Ungranted
        } else if self.packages.is_empty() {
            table
                .take_if_present(SKILL_READ_NAME)
                .unwrap_or(ToolState::Unavailable)
        } else {
            table.take(SKILL_READ_NAME)
        };
        let skills = self
            .packages
            .iter()
            .zip(self.listing().1)
            .map(|(package, catalog)| SkillRow {
                name: package.name.clone(),
                source: package.root_path.clone(),
                described: !package.description.trim().is_empty(),
                catalog,
                scripts: package
                    .scripts
                    .iter()
                    .map(|script| ScriptRow {
                        name: script.name.clone(),
                        state: self.script_state(package, script, table, granted),
                    })
                    .collect(),
            })
            .collect();
        let rejected = self
            .diagnostics
            .iter()
            .map(|diagnostic| RejectedSkill {
                source: diagnostic.path.clone(),
                reason: reject_reason(&diagnostic.error),
            })
            .collect();
        SkillsCapability {
            instructions,
            skills,
            rejected,
        }
    }

    fn script_state(
        &self,
        package: &SkillPackage,
        script: &SkillScript,
        table: &mut ToolTable,
        granted: bool,
    ) -> ScriptState {
        if !script.executable {
            return ScriptState::NotExecutable;
        }
        if !granted {
            return ScriptState::Tool(ToolState::Ungranted);
        }
        if !self.confines_processes {
            return ScriptState::Unconfined;
        }
        ScriptState::Tool(table.take(&script_tool_name(package, script)))
    }
}

fn reject_reason(error: &str) -> SkillRejectReason {
    match error {
        "duplicate skill name" => SkillRejectReason::DuplicateName,
        "SKILL.md exceeds 64 KiB" => SkillRejectReason::TooLarge,
        "expected a regular SKILL.md" => SkillRejectReason::NotRegularFile,
        "invalid skill name" => SkillRejectReason::InvalidName,
        _ => SkillRejectReason::Unreadable,
    }
}

fn script_tool_name(package: &SkillPackage, script: &SkillScript) -> String {
    crate::tools::registry::extension_tool_name("skill", &[&package.id, &script.name])
}

pub(crate) struct SkillRead(BTreeMap<String, String>);

impl SkillRead {
    pub(crate) fn tool(self) -> Tool {
        Tool {
            name: SKILL_READ_NAME.into(),
            description: "Read a loaded skill's instructions by exact name.".into(),
            input_schema: serde_json::json!({
                "type":"object", "properties":{"name":{"type":"string"}},
                "required":["name"], "additionalProperties":false
            }),
            output_schema: serde_json::json!({
                "type":"object", "properties":{"body":{"type":"string"}}, "required":["body"]
            }),
            feature: FeatureId::new(EXTENSION_SKILLS).expect("static feature"),
            effect: ToolEffectContract::read_only(),
            distillable: false,
            handler: Arc::new(self),
        }
    }
}

#[async_trait::async_trait]
impl ToolHandler for SkillRead {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let name = input["name"].as_str().context("expected a skill name")?;
        let body = self.0.get(name).context("unknown skill")?;
        Ok(serde_json::json!({ "body": body }))
    }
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

/// One tool per executable script; each runs confined by `sandbox`.
pub fn script_tools(packages: &[SkillPackage], sandbox: &Arc<Sandbox>) -> Vec<Tool> {
    let mut registrations = Vec::new();
    for package in packages {
        for script in package.scripts.iter().filter(|script| script.executable) {
            registrations.push(Tool {
                name: script_tool_name(package, script),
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
                distillable: false,
                handler: Arc::new(SkillScriptHandler {
                    script_path: PathBuf::from(&script.path),
                    root_path: PathBuf::from(&package.root_path),
                    sandbox: sandbox.clone(),
                }),
            });
        }
    }
    registrations
}

struct SkillScriptHandler {
    script_path: PathBuf,
    root_path: PathBuf,
    sandbox: Arc<Sandbox>,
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

        // The script runs confined in its own process group with an empty
        // environment, reading but not writing its package; a timeout or a
        // stopped turn kills the whole group, and output is bounded.
        let confinement = self.sandbox.program_confinement(Some((&self.root_path, Access::Read))).map_err(NoToolEffect::new)?;
        let invocation = Invocation::Exec { path: &self.script_path, args: &args };
        let output = crate::tools::process::run_program(
            Program { invocation, confinement },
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
    fn catalog_keeps_the_prompt_budget_and_distinguishes_script_restrictions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("scripts")).unwrap();
        let script = root.join("scripts/run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let description = "界".repeat(1500);
        std::fs::write(
            root.join("SKILL.md"),
            format!("---\nname: Demo\ndescription: {description}\n---\nprivate body"),
        )
        .unwrap();
        let report = load_skill_roots(&[root.display().to_string()]);
        let catalog = SkillCatalog::new(report, false);
        let prefix =
            "Available skills. Call skill_read(name) for instructions before use.\n- Demo: ";
        let expected = format!("{prefix}{}…", "界".repeat((4096 - prefix.len() - 3) / 3));
        assert_eq!(catalog.guidance(), expected);

        let mode = Default::default();
        let mut table = ToolTable::classify(&[], Some(&[]), &mode, &mode);
        let granted = catalog.capabilities(&mut table, true);
        assert_eq!(granted.skills[0].catalog, CatalogListing::Truncated);
        assert_eq!(granted.skills[0].scripts[0].state, ScriptState::Unconfined);
        let restricted = catalog.capabilities(&mut table, false);
        assert_eq!(restricted.instructions, ToolState::Ungranted);
        assert_eq!(
            restricted.skills[0].scripts[0].state,
            ScriptState::Tool(ToolState::Ungranted)
        );
    }

    #[test]
    fn skill_files_are_bounded_and_names_are_unambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (id, text) in [
            ("a", "---\nname: demo\n---\nfirst".to_owned()),
            ("b", "---\nname: demo\n---\nsecond".to_owned()),
            ("c", "---\nname: ../other\n---\ninvalid".to_owned()),
            ("d", "x".repeat(MAX_SKILL_BYTES + 1)),
        ] {
            std::fs::create_dir(root.join(id)).unwrap();
            std::fs::write(root.join(id).join("SKILL.md"), text).unwrap();
        }
        let report = load_skill_roots(&[root.to_str().unwrap().into()]);
        assert_eq!(report.packages.len(), 1);
        assert_eq!(report.packages[0].id, "a");
        assert_eq!(report.diagnostics.len(), 3);
    }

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

    /// A skill script runs from its package in the protected skills directory: it
    /// reads its package, writes nothing there, reads no other package, and gets
    /// none of the daemon's environment. Without sandbox-exec it does not run.
    #[tokio::test]
    async fn a_skill_script_runs_confined_to_reading_its_own_package() {
        use crate::tools::confinement::ProcessPolicy;
        use crate::tools::sandbox::{ProtectedPath, Protection, SandboxLimits};
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        let package = skills.join("demo");
        std::fs::create_dir_all(package.join("scripts")).unwrap();
        std::fs::create_dir_all(skills.join("other")).unwrap();
        std::fs::write(package.join("SKILL.md"), "---\nname: Demo\n---\nbody").unwrap();
        std::fs::write(skills.join("other/SKILL.md"), "other skill").unwrap();
        let script = package.join("scripts/probe.sh");
        std::fs::write(&script, "#!/bin/sh\nhead -1 SKILL.md\nenv\ncat ../other/SKILL.md\ntouch written\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let report = load_skill_roots(&[skills.to_string_lossy().to_string()]);
        let protected = [ProtectedPath::new(&skills, Protection::DaemonOwned)];
        let scope = FeatureScopeId::new(11);
        let features = crate::features::standard_snapshot();
        let context = ToolInvocationContext::new(scope, &features);
        let run = |policy: ProcessPolicy| {
            let sandbox = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &protected, &[], policy).unwrap();
            let registry = ToolRegistry::new();
            let registrations = register_skill_tools(&report.packages, &registry, scope, &sandbox).unwrap();
            let snapshot = registry.snapshot(scope, &features);
            let name = crate::tools::registry::extension_tool_name("skill", &["demo", "probe"]);
            let context = &context;
            async move {
                let result = snapshot.execute(&name, &serde_json::json!({}), context).await;
                drop(registrations);
                result
            }
        };

        let result = run(ProcessPolicy::default()).await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.output["stdout"].as_str().unwrap().lines().next(), Some("---"));
        assert!(!result.output["stdout"].as_str().unwrap().contains("HOME="), "{}", result.output);
        let stderr = result.output["stderr"].as_str().unwrap();
        assert!(stderr.contains("../other/SKILL.md: Operation not permitted") && stderr.contains("written: Operation not permitted"), "{stderr}");
        assert!(!package.join("written").exists());

        let unconfined = run(ProcessPolicy::probe("/nonexistent/sandbox-exec".into(), Vec::new()).await).await;
        assert_eq!(unconfined.error.as_deref(), Some("process confinement unavailable"));
        assert_eq!(unconfined.outcome, miumiu_core::tool::ToolOutcome::FailedNoEffect);
    }
}

use crate::features::FeatureScopeId;
use crate::tools::registry::{ToolRegistration, ToolRegistry};
pub fn register_skill_tools(
    packages: &[SkillPackage],
    registry: &ToolRegistry,
    scope: FeatureScopeId,
    sandbox: &Arc<Sandbox>,
) -> anyhow::Result<Vec<ToolRegistration>> {
    script_tools(packages, sandbox)
        .into_iter()
        .map(|t| registry.register_scoped(scope, t))
        .collect()
}
