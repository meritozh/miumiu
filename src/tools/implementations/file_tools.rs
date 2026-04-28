use crate::tools::registry::ToolRegistry;
use crate::tools::types::{ToolHandler, ToolImplementation};
use std::path::Path;

struct ReadHandler;
impl ToolHandler for ReadHandler {
    fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let content = std::fs::read_to_string(path)?;
        Ok(serde_json::json!({ "content": content }))
    }
}

struct WriteHandler;
impl ToolHandler for WriteHandler {
    fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing content"))?;
        if let Some(parent) = Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)?;
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct EditHandler;
impl ToolHandler for EditHandler {
    fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let old_text = input["oldText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing oldText"))?;
        let new_text = input["newText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing newText"))?;
        let content = std::fs::read_to_string(path)?;
        if !content.contains(old_text) {
            anyhow::bail!("oldText not found in {path}");
        }
        let new_content = content.replace(old_text, new_text);
        std::fs::write(path, new_content)?;
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct GlobHandler;
impl ToolHandler for GlobHandler {
    fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing pattern"))?;
        let base = input["path"].as_str().unwrap_or(".");
        let mut results = Vec::new();
        collect_glob(base, pattern, &mut results)?;
        Ok(serde_json::json!({ "files": results }))
    }
}

struct GrepHandler;
impl ToolHandler for GrepHandler {
    fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing pattern"))?;
        let base = input["path"].as_str().unwrap_or(".");
        let mut results = Vec::new();
        grep_files(base, pattern, &mut results)?;
        Ok(serde_json::json!({ "matches": results }))
    }
}

fn collect_glob(base: &str, pattern: &str, results: &mut Vec<String>) -> std::io::Result<()> {
    let entries = std::fs::read_dir(base)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path_str = path.to_string_lossy().to_string();
        if path.is_dir() {
            collect_glob(&path_str, pattern, results)?;
        } else if match_pattern(&name, pattern) {
            results.push(path_str);
        }
    }
    Ok(())
}

fn match_pattern(name: &str, pattern: &str) -> bool {
    if pattern.contains('*') {
        let parts: Vec<&str> = pattern.split('*').collect();
        if parts.len() == 2 {
            name.starts_with(parts[0]) && name.ends_with(parts[1])
        } else {
            name.contains(pattern.trim_matches('*'))
        }
    } else {
        name == pattern
    }
}

fn grep_files(
    base: &str,
    pattern: &str,
    results: &mut Vec<serde_json::Value>,
) -> std::io::Result<()> {
    let entries = std::fs::read_dir(base)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            grep_files(&path.to_string_lossy(), pattern, results)?;
        } else {
            let content = std::fs::read_to_string(&path)?;
            for (i, line) in content.lines().enumerate() {
                if line.contains(pattern) {
                    results.push(serde_json::json!({
                        "file": path.to_string_lossy(),
                        "line": i + 1,
                        "content": line,
                    }));
                    if results.len() >= 50 {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn register_file_tools(registry: &mut ToolRegistry) {
    let tools: Vec<(&str, Box<dyn ToolHandler>)> = vec![
        ("read", Box::new(ReadHandler)),
        ("write", Box::new(WriteHandler)),
        ("edit", Box::new(EditHandler)),
        ("glob", Box::new(GlobHandler)),
        ("grep", Box::new(GrepHandler)),
    ];
    for (name, handler) in tools {
        registry.register_implementation(ToolImplementation {
            interface_name: name.to_string(),
            name: format!("{name}_default"),
            priority: 0,
            handler,
        });
    }
}
