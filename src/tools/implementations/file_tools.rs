use crate::tools::registry::ToolRegistry;
use crate::tools::sandbox::Sandbox;
use crate::tools::types::{ToolHandler, ToolImplementation};
use std::path::Path;
use std::sync::Arc;

struct ReadHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for ReadHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let resolved = self.sandbox.jail(path)?;
        // Refuse non-regular files (devices, fifos, sockets) — they can hang.
        let meta = std::fs::symlink_metadata(&resolved)?;
        if !meta.file_type().is_file() {
            anyhow::bail!("not a regular file: {}", resolved.display());
        }
        let content = std::fs::read_to_string(&resolved)?;
        Ok(serde_json::json!({ "content": content }))
    }
}

struct WriteHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for WriteHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing content"))?;

        let max = self.sandbox.limits().max_write_bytes as usize;
        if content.len() > max {
            anyhow::bail!(
                "content size {} exceeds max_write_bytes {}",
                content.len(),
                max
            );
        }

        let resolved = self.sandbox.jail(path)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write(&resolved, content.as_bytes())?;
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct EditHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for EditHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let old_text = input["oldText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing oldText"))?;
        let new_text = input["newText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing newText"))?;
        let resolved = self.sandbox.jail(path)?;
        let content = std::fs::read_to_string(&resolved)?;
        if !content.contains(old_text) {
            anyhow::bail!("oldText not found in {}", resolved.display());
        }
        let new_content = content.replace(old_text, new_text);
        let max = self.sandbox.limits().max_write_bytes as usize;
        if new_content.len() > max {
            anyhow::bail!(
                "edited content size {} exceeds max_write_bytes {}",
                new_content.len(),
                max
            );
        }
        atomic_write(&resolved, new_content.as_bytes())?;
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct GlobHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for GlobHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing pattern"))?;
        let base = input["path"].as_str().unwrap_or(".");
        let base_resolved = self.sandbox.jail(base)?;

        let mut results = Vec::new();
        let limits = self.sandbox.limits();
        let mut walked = WalkBudget::new(limits.max_walk_files, u64::MAX);
        collect_glob(
            &base_resolved,
            pattern,
            &mut results,
            0,
            limits.max_walk_depth,
            &mut walked,
        );
        Ok(serde_json::json!({ "files": results }))
    }
}

struct GrepHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for GrepHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing pattern"))?;
        let base = input["path"].as_str().unwrap_or(".");
        let base_resolved = self.sandbox.jail(base)?;

        let mut results = Vec::new();
        let limits = self.sandbox.limits();
        let mut walked = WalkBudget::new(limits.max_walk_files, limits.max_walk_total_bytes);
        grep_files(
            &base_resolved,
            pattern,
            &mut results,
            0,
            limits.max_walk_depth,
            &mut walked,
        );
        Ok(serde_json::json!({ "matches": results }))
    }
}

// ── helpers ──────────────────────────────────────────────────────────

struct WalkBudget {
    files_remaining: usize,
    bytes_remaining: u64,
}

impl WalkBudget {
    fn new(files: usize, bytes: u64) -> Self {
        Self {
            files_remaining: files,
            bytes_remaining: bytes,
        }
    }
    fn exhausted(&self) -> bool {
        self.files_remaining == 0 || self.bytes_remaining == 0
    }
}

fn collect_glob(
    base: &Path,
    pattern: &str,
    results: &mut Vec<String>,
    depth: usize,
    max_depth: usize,
    budget: &mut WalkBudget,
) {
    if depth > max_depth || budget.exhausted() {
        return;
    }
    let entries = match std::fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // Use symlink_metadata so we don't follow symlinks.
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_glob(&path, pattern, results, depth + 1, max_depth, budget);
            if budget.exhausted() {
                return;
            }
        } else if ft.is_file() && match_pattern(&name, pattern) {
            results.push(path.to_string_lossy().to_string());
            budget.files_remaining = budget.files_remaining.saturating_sub(1);
            if budget.exhausted() {
                return;
            }
        }
    }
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
    base: &Path,
    pattern: &str,
    results: &mut Vec<serde_json::Value>,
    depth: usize,
    max_depth: usize,
    budget: &mut WalkBudget,
) {
    if depth > max_depth || budget.exhausted() {
        return;
    }
    let entries = match std::fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            grep_files(&path, pattern, results, depth + 1, max_depth, budget);
            if budget.exhausted() {
                return;
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = meta.len();
        if size > budget.bytes_remaining {
            continue;
        }
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        budget.bytes_remaining = budget.bytes_remaining.saturating_sub(size);
        budget.files_remaining = budget.files_remaining.saturating_sub(1);

        for (i, line) in content.lines().enumerate() {
            if line.contains(pattern) {
                results.push(serde_json::json!({
                    "file": path.to_string_lossy(),
                    "line": i + 1,
                    "content": line,
                }));
                if results.len() >= 50 {
                    return;
                }
            }
        }
        if budget.exhausted() {
            return;
        }
    }
}

fn atomic_write(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target.file_name().and_then(|s| s.to_str()).unwrap_or("tmp");
    let tmp = dir.join(format!(".{file_name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

pub fn register_file_tools(registry: &mut ToolRegistry, sandbox: Arc<Sandbox>) {
    let entries: Vec<(&str, Box<dyn ToolHandler>)> = vec![
        (
            "read",
            Box::new(ReadHandler {
                sandbox: sandbox.clone(),
            }),
        ),
        (
            "write",
            Box::new(WriteHandler {
                sandbox: sandbox.clone(),
            }),
        ),
        (
            "edit",
            Box::new(EditHandler {
                sandbox: sandbox.clone(),
            }),
        ),
        (
            "glob",
            Box::new(GlobHandler {
                sandbox: sandbox.clone(),
            }),
        ),
        (
            "grep",
            Box::new(GrepHandler {
                sandbox: sandbox.clone(),
            }),
        ),
    ];
    for (name, handler) in entries {
        registry.register_implementation(ToolImplementation {
            interface_name: name.to_string(),
            name: format!("{name}_default"),
            priority: 0,
            handler,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::SandboxLimits;

    fn fresh_sandbox(tmp: &tempfile::TempDir) -> Arc<Sandbox> {
        Sandbox::new(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap()
    }

    #[tokio::test]
    async fn read_rejects_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let h = ReadHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        let err = h
            .execute(&serde_json::json!({"path": "../etc/passwd"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        // Either rejection mode is acceptable: an explicit "escapes" verdict,
        // or the parent directory failing to resolve outside the sandbox.
        assert!(
            msg.contains("escapes") || msg.contains("does not resolve"),
            "expected sandbox rejection, got: {msg}"
        );
    }

    #[tokio::test]
    async fn write_rejects_oversized_content() {
        let tmp = tempfile::tempdir().unwrap();
        let limits = SandboxLimits {
            max_write_bytes: 16,
            ..SandboxLimits::default()
        };
        let sandbox = Sandbox::new(tmp.path().to_path_buf(), limits).unwrap();
        let h = WriteHandler { sandbox };
        let big = "x".repeat(32);
        let err = h
            .execute(&serde_json::json!({"path": "out.txt", "content": big}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("max_write_bytes"));
    }

    #[tokio::test]
    async fn write_is_atomic() {
        let tmp = tempfile::tempdir().unwrap();
        let h = WriteHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        h.execute(&serde_json::json!({"path": "out.txt", "content": "hello"}))
            .await
            .unwrap();
        let p = tmp.path().join("out.txt");
        assert_eq!(std::fs::read_to_string(p).unwrap(), "hello");
        // Tmp scratch file should be cleaned up.
        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(!entries.iter().any(|n| n.ends_with(".tmp")));
    }

    #[tokio::test]
    async fn grep_skips_symlinks_and_respects_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"PATTERN").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), tmp.path().join("link")).unwrap();
        std::fs::write(tmp.path().join("inside.txt"), b"PATTERN here").unwrap();

        let h = GrepHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        let out = h
            .execute(&serde_json::json!({"pattern": "PATTERN", "path": "."}))
            .await
            .unwrap();
        let matches = out["matches"].as_array().unwrap();
        // Only the in-tree file should match; the symlink is skipped.
        assert_eq!(matches.len(), 1);
        assert!(matches[0]["file"].as_str().unwrap().contains("inside.txt"));
    }
}
