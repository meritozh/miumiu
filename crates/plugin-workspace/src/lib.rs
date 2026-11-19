use miumiu_core::profiles::{FeatureId, WORKSPACE_READ, WORKSPACE_WRITE};

use miumiu_contracts::tool::{
    NativeHandler as ToolHandler, NativeTool as Tool, Stopped, ToolEffectContract,
};
use miumiu_contracts::workspace::{Workspace, WORKSPACE};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

struct ReadHandler {
    sandbox: Arc<dyn Workspace>,
}
#[async_trait::async_trait]
impl ToolHandler for ReadHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let resolved = self.sandbox.jail(path)?;
        let file = self.sandbox.open_regular(&resolved)?;
        let meta = file.metadata()?;
        let max = self.sandbox.limits().max_read_bytes as usize;
        let file_size = meta.len() as usize;
        let truncated = file_size > max;

        let mut content = String::new();
        let bytes_to_read = if truncated { max } else { file_size };
        file.take(bytes_to_read as u64)
            .read_to_string(&mut content)?;

        if input["lineNumbers"].as_bool().unwrap_or(false) {
            use std::fmt::Write;
            let mut numbered = String::new();
            for (index, line) in content.split_inclusive('\n').enumerate() {
                write!(&mut numbered, "{}: {line}", index + 1)?;
            }
            content = numbered;
        }

        if truncated {
            content.push_str(&format!(
                "\n\n... [truncated: file is {file_size} bytes, only first {max} bytes shown]"
            ));
        }
        Ok(serde_json::json!({
            "content": content,
            "truncated": truncated,
            "file_size_bytes": file_size,
        }))
    }
}

struct WriteHandler {
    sandbox: Arc<dyn Workspace>,
    approved: Option<Arc<dyn miumiu_contracts::workspace::ApprovedTarget>>,
}
#[async_trait::async_trait]
impl ToolHandler for WriteHandler {
    fn prepare_approval(
        &self,
        input: &serde_json::Value,
    ) -> anyhow::Result<Option<miumiu_contracts::tool::PreparedEffect<Arc<dyn ToolHandler>>>> {
        let target = self.sandbox.pin_target(
            input["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing path"))?,
        )?;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing content"))?;
        anyhow::ensure!(
            content.len() as u64 <= self.sandbox.limits().max_write_bytes,
            "write exceeds byte limit"
        );
        let description = format!(
            "Write {} ({} → {} bytes)",
            target.path().display(),
            target.prior_bytes().unwrap_or(0),
            content.len()
        );
        let effective_input = serde_json::json!({"workspace":self.sandbox.root(),"path":target.path(),"target":target.witness(),"content":content});
        Ok(Some(miumiu_contracts::tool::PreparedEffect {
            effective_input,
            description,
            handler: Arc::new(Self {
                sandbox: self.sandbox.clone(),
                approved: Some(target),
            }),
        }))
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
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

        if let Some(target) = &self.approved {
            target.replace(content.as_bytes())?;
        } else {
            self.sandbox
                .replace(&self.sandbox.jail(path)?, content.as_bytes())?;
        }
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct EditHandler {
    sandbox: Arc<dyn Workspace>,
    approved: Option<Arc<dyn miumiu_contracts::workspace::ApprovedTarget>>,
}
#[async_trait::async_trait]
impl ToolHandler for EditHandler {
    fn prepare_approval(
        &self,
        input: &serde_json::Value,
    ) -> anyhow::Result<Option<miumiu_contracts::tool::PreparedEffect<Arc<dyn ToolHandler>>>> {
        let target = self.sandbox.pin_target(
            input["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing path"))?,
        )?;
        let prior = target
            .prior_bytes()
            .ok_or_else(|| anyhow::anyhow!("edit target missing"))?;
        let old = input["oldText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing oldText"))?;
        let new = input["newText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing newText"))?;
        let description = format!(
            "Edit {} ({} bytes): replace each {}-byte match with {} bytes",
            target.path().display(),
            prior,
            old.len(),
            new.len()
        );
        let effective_input = serde_json::json!({"workspace":self.sandbox.root(),"path":target.path(),"target":target.witness(),"oldText":old,"newText":new});
        Ok(Some(miumiu_contracts::tool::PreparedEffect {
            effective_input,
            description,
            handler: Arc::new(Self {
                sandbox: self.sandbox.clone(),
                approved: Some(target),
            }),
        }))
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let old_text = input["oldText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing oldText"))?;
        let new_text = input["newText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing newText"))?;
        let file = match &self.approved {
            Some(target) => target.open_regular()?,
            None => self.sandbox.open_regular(&self.sandbox.jail(path)?)?,
        };
        let mut content = String::new();
        let limit = self.sandbox.limits().max_read_bytes;
        file.take(limit.saturating_add(1))
            .read_to_string(&mut content)?;
        anyhow::ensure!(content.len() as u64 <= limit, "edit exceeds max_read_bytes");
        if !content.contains(old_text) {
            anyhow::bail!("oldText not found in {}", path);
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
        if let Some(target) = &self.approved {
            target.replace(new_content.as_bytes())?;
        } else {
            self.sandbox
                .replace(&self.sandbox.jail(path)?, new_content.as_bytes())?;
        }
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct GlobHandler {
    sandbox: Arc<dyn Workspace>,
}
#[async_trait::async_trait]
impl ToolHandler for GlobHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing pattern"))?;
        let base = input["path"].as_str().unwrap_or(".");
        let base_resolved = self.sandbox.jail(base)?;
        anyhow::ensure!(
            std::fs::symlink_metadata(&base_resolved)?.is_dir(),
            "glob path must be a directory"
        );
        let pattern = glob::Pattern::new(pattern)?;

        let mut results = Vec::new();
        let limits = self.sandbox.limits();
        let mut walked = WalkBudget::new(limits.max_walk_files, u64::MAX);
        let complete = collect_glob(
            &base_resolved,
            &base_resolved,
            &pattern,
            &mut results,
            0,
            limits.max_walk_depth,
            &mut walked,
        );
        Ok(serde_json::json!({ "files": results, "truncated": !complete }))
    }
}

struct GrepHandler {
    sandbox: Arc<dyn Workspace>,
}
#[async_trait::async_trait]
impl ToolHandler for GrepHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing pattern"))?;
        let base = input["path"].as_str().unwrap_or(".");
        let base_resolved = self.sandbox.jail(base)?;

        let mut results = Vec::new();
        let limits = self.sandbox.limits();
        let mut walked = WalkBudget::new(limits.max_walk_files, limits.max_walk_total_bytes);
        let metadata = std::fs::symlink_metadata(&base_resolved)?;
        if metadata.is_file() {
            grep_file(&base_resolved, pattern, &mut results, &mut walked)?;
        } else if metadata.is_dir() {
            grep_files(
                &base_resolved,
                pattern,
                &mut results,
                0,
                limits.max_walk_depth,
                &mut walked,
            );
        } else {
            anyhow::bail!("search path is not a regular file or directory");
        }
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
    root: &Path,
    pattern: &glob::Pattern,
    results: &mut Vec<String>,
    depth: usize,
    max_depth: usize,
    budget: &mut WalkBudget,
) -> bool {
    if depth > max_depth || budget.exhausted() {
        return false;
    }
    let entries = match std::fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return false,
    };
    let mut complete = true;
    for entry in entries {
        if budget.exhausted() {
            return false;
        }
        budget.files_remaining -= 1;
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            complete &= collect_glob(&path, root, pattern, results, depth + 1, max_depth, budget);
        } else if ft.is_file()
            && pattern.matches_path_with(
                if pattern.as_str().contains('/') {
                    path.strip_prefix(root).unwrap_or(&path)
                } else {
                    Path::new(&name)
                },
                glob::MatchOptions {
                    require_literal_separator: true,
                    ..Default::default()
                },
            )
        {
            results.push(path.to_string_lossy().to_string());
        }
    }
    complete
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

        let _ = grep_file(&path, pattern, results, budget);
        if results.len() >= 50 || budget.exhausted() {
            return;
        }
    }
}

fn grep_file(
    path: &Path,
    pattern: &str,
    results: &mut Vec<serde_json::Value>,
    budget: &mut WalkBudget,
) -> std::io::Result<()> {
    use std::io::BufRead;
    if budget.exhausted() || results.len() >= 50 {
        return Ok(());
    }
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size > budget.bytes_remaining {
        return Err(std::io::Error::other("file exceeds the search byte budget"));
    }
    budget.bytes_remaining -= size;
    budget.files_remaining -= 1;
    // Cap the read even if the file grows after metadata was inspected.
    for (index, line) in std::io::BufReader::new(file.take(size)).lines().enumerate() {
        let line = line?;
        if line.contains(pattern) {
            results.push(
                serde_json::json!({"file":path.to_string_lossy(),"line":index+1,"content":line}),
            );
            if results.len() >= 50 {
                break;
            }
        }
    }
    Ok(())
}

/// Register file tools (read, write, edit, glob, grep) as complete `Tool` structs.

pub fn file_tools(sandbox: Arc<dyn Workspace>) -> Vec<Tool> {
    vec![
        Tool {
            name: "read".into(),
            description: "Read a text file. Set lineNumbers=true when you need precise line citations; omit it or use false/null for unmodified file contents.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" }, "lineNumbers": { "type":["boolean","null"] } },
                "required": ["path"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "content": { "type": "string" },
                    "truncated": { "type": "boolean" },
                    "file_size_bytes": { "type": "integer" }
                },
                "required": ["content", "truncated", "file_size_bytes"]
            }),
            feature: FeatureId::new(WORKSPACE_READ).expect("static feature id is valid"),
            effect: ToolEffectContract::read_only().with_concurrent_reads(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(ReadHandler {
                sandbox: sandbox.clone(),
            }),
        },
        Tool {
            name: "write".into(),
            description: "Create or overwrite files".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                },
                "required": ["path", "content"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": { "ok": { "const": true } },
                "required": ["ok"]
            }),
            feature: FeatureId::new(WORKSPACE_WRITE).expect("static feature id is valid"),
            effect: ToolEffectContract::non_idempotent_write(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(WriteHandler {
                approved:None, sandbox: sandbox.clone(),
            }),
        },
        Tool {
            name: "edit".into(),
            description: "Search-and-replace edits".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "oldText": { "type": "string" },
                    "newText": { "type": "string" },
                },
                "required": ["path", "oldText", "newText"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": { "ok": { "const": true } },
                "required": ["ok"]
            }),
            feature: FeatureId::new(WORKSPACE_WRITE).expect("static feature id is valid"),
            effect: ToolEffectContract::non_idempotent_write(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(EditHandler {
                approved:None, sandbox: sandbox.clone(),
            }),
        },
        Tool {
            name: "glob".into(),
            description: "Find files by glob pattern below path. Patterns containing / match paths relative to that directory (corpus/*, **/*.txt); other patterns match file names recursively. Hidden files and symlinks are excluded. A truncated result means limits or unreadable entries prevented a complete search; an empty partial result does not prove no matches exist.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                },
                "required": ["pattern"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "files": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                },
                "required": ["files"]
            }),
            feature: FeatureId::new(WORKSPACE_READ).expect("static feature id is valid"),
            effect: ToolEffectContract::read_only().with_concurrent_reads(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(GlobHandler {
                sandbox: sandbox.clone(),
            }),
        },
        Tool {
            name: "grep".into(),
            description: "Search a regular file or directory recursively for a literal, case-sensitive substring; returns matching text and one-based line numbers. Patterns are not regular expressions.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                },
                "required": ["pattern"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "matches": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "file": { "type": "string" },
                                "line": { "type": "integer" },
                                "content": { "type": "string" }
                            },
                            "required": ["file", "line", "content"]
                        }
                    }
                },
                "required": ["matches"]
            }),
            feature: FeatureId::new(WORKSPACE_READ).expect("static feature id is valid"),
            effect: ToolEffectContract::read_only().with_concurrent_reads(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(GrepHandler { sandbox }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_sandbox::{Sandbox, SandboxLimits};

    fn fresh_sandbox(tmp: &tempfile::TempDir) -> Arc<dyn Workspace> {
        Sandbox::new(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap()
    }

    fn context() -> fn() -> bool {
        || false
    }

    #[tokio::test]
    async fn live_quality_read_can_supply_citable_lines_without_changing_plain_reads() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("source.txt"), "alpha\n证据\n").unwrap();
        let handler = ReadHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        let plain = handler
            .execute(&serde_json::json!({"path":"source.txt"}), &context())
            .await
            .unwrap();
        assert_eq!(plain["content"], "alpha\n证据\n");
        let numbered = handler
            .execute(
                &serde_json::json!({"path":"source.txt","lineNumbers":true}),
                &context(),
            )
            .await
            .unwrap();
        assert_eq!(numbered["content"], "1: alpha\n2: 证据\n");
        assert_eq!(numbered["file_size_bytes"], plain["file_size_bytes"]);
    }

    #[tokio::test]
    async fn live_quality_glob_matches_workspace_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("corpus")).unwrap();
        std::fs::write(tmp.path().join("corpus/wal.txt"), "public source").unwrap();
        std::fs::write(tmp.path().join("other.txt"), "unrelated").unwrap();
        let handler = GlobHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        for (pattern, count) in [("**/*", 2), ("corpus/*", 1), ("*.txt", 2), ("missing/*", 0)] {
            let found = handler
                .execute(
                    &serde_json::json!({"path":".","pattern":pattern}),
                    &context(),
                )
                .await
                .unwrap();
            assert_eq!(found["files"].as_array().unwrap().len(), count, "{pattern}");
        }
    }

    #[tokio::test]
    async fn live_quality_glob_reports_incomplete_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("first.bin"), "first").unwrap();
        std::fs::write(tmp.path().join("second.bin"), "second").unwrap();
        let handler = GlobHandler {
            sandbox: Sandbox::new(
                tmp.path().to_path_buf(),
                SandboxLimits {
                    max_walk_files: 1,
                    ..SandboxLimits::default()
                },
            )
            .unwrap(),
        };
        let input = serde_json::json!({"path":".","pattern":"*.txt"});
        let partial = handler.execute(&input, &context()).await.unwrap();
        assert_eq!(partial["files"], serde_json::json!([]));
        assert_eq!(
            partial["truncated"], true,
            "budget exhaustion cannot prove that no matching file exists"
        );
        std::fs::remove_file(tmp.path().join("second.bin")).unwrap();
        let complete = handler.execute(&input, &context()).await.unwrap();
        assert_eq!(
            complete["truncated"], false,
            "an exact-budget complete scan is still complete"
        );
        std::fs::create_dir(tmp.path().join("nested")).unwrap();
        let shallow = GlobHandler {
            sandbox: Sandbox::new(
                tmp.path().to_path_buf(),
                SandboxLimits {
                    max_walk_depth: 0,
                    ..SandboxLimits::default()
                },
            )
            .unwrap(),
        };
        assert_eq!(
            shallow.execute(&input, &context()).await.unwrap()["truncated"],
            true
        );
    }

    #[tokio::test]
    async fn read_rejects_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let h = ReadHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        let err = h
            .execute(&serde_json::json!({"path": "../etc/passwd"}), &context())
            .await
            .unwrap_err();
        let msg = err.to_string();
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
        let h = WriteHandler {
            sandbox,
            approved: None,
        };
        let big = "x".repeat(32);
        let err = h
            .execute(
                &serde_json::json!({"path": "out.txt", "content": big}),
                &context(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("max_write_bytes"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn write_and_edit_do_not_follow_temp_links_or_publish_partial_contents() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(external.path(), b"sentinel").unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join(".out.tmp")).unwrap();
        let sb = fresh_sandbox(&dir);
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..12 {
            let sandbox = sb.clone();
            tasks.spawn(async move {
                WriteHandler {
                    sandbox,
                    approved: None,
                }
                .execute(
                    &serde_json::json!({"path":"out","content":format!("record-{i}")}),
                    &context(),
                )
                .await
                .unwrap();
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        EditHandler {
            sandbox: sb,
            approved: None,
        }
        .execute(
            &serde_json::json!({"path":"out","oldText":"record-","newText":"value-"}),
            &context(),
        )
        .await
        .unwrap();
        let path = dir.path().join("out");
        assert!(path.symlink_metadata().unwrap().is_file());
        let value = std::fs::read_to_string(path).unwrap();
        assert!((0..12).any(|i| value == format!("value-{i}")));
        assert_eq!(std::fs::read(external.path()).unwrap(), b"sentinel");
    }

    #[tokio::test]
    async fn write_is_atomic() {
        let tmp = tempfile::tempdir().unwrap();
        let h = WriteHandler {
            approved: None,
            sandbox: fresh_sandbox(&tmp),
        };
        h.execute(
            &serde_json::json!({"path": "out.txt", "content": "hello"}),
            &context(),
        )
        .await
        .unwrap();
        let p = tmp.path().join("out.txt");
        assert_eq!(std::fs::read_to_string(p).unwrap(), "hello");
        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(!entries.iter().any(|n| n.ends_with(".tmp")));
    }

    #[tokio::test]
    async fn live_quality_grep_accepts_a_file_and_returns_exact_line_numbers() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("reference.txt"),
            "Source: https://www.sqlite.org/wal.html\nreaders and writers\nWAL allows one writer\n",
        )
        .unwrap();
        let handler = GrepHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        let matches = handler
            .execute(
                &serde_json::json!({"path":"reference.txt","pattern":"WAL"}),
                &context(),
            )
            .await
            .unwrap();
        assert_eq!(matches["matches"].as_array().unwrap().len(), 1);
        assert_eq!(matches["matches"][0]["line"], 3);
        assert_eq!(matches["matches"][0]["content"], "WAL allows one writer");
        let absent = handler
            .execute(
                &serde_json::json!({"path":"reference.txt","pattern":"NOT_PRESENT"}),
                &context(),
            )
            .await
            .unwrap();
        assert!(absent["matches"].as_array().unwrap().is_empty());
        assert!(handler
            .execute(
                &serde_json::json!({"path":"missing.txt","pattern":"WAL"}),
                &context()
            )
            .await
            .is_err());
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
            .execute(
                &serde_json::json!({"pattern": "PATTERN", "path": "."}),
                &context(),
            )
            .await
            .unwrap();
        let matches = out["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0]["file"].as_str().unwrap().contains("inside.txt"));
    }
}

pub struct WorkspaceReadFeaturePlugin;
#[async_trait::async_trait]
impl nucleus_core::Plugin for WorkspaceReadFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workspace-read"
    }
    fn inject(&self) -> &[String] {
        static DEPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        DEPS.get_or_init(|| {
            vec![
                miumiu_contracts::tool::NATIVE_TOOLS.name().into(),
                WORKSPACE.name().into(),
            ]
        })
    }
    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        let tools = file_tools(ctx.service_key(WORKSPACE)?)
            .into_iter()
            .filter(|t| t.feature.as_str() == WORKSPACE_READ)
            .collect();
        miumiu_contracts::tool::install(&ctx, self.name(), tools)
    }
}

pub struct WorkspaceWriteFeaturePlugin;
#[async_trait::async_trait]
impl nucleus_core::Plugin for WorkspaceWriteFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workspace-write"
    }
    fn inject(&self) -> &[String] {
        static DEPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        DEPS.get_or_init(|| {
            vec![
                miumiu_contracts::tool::NATIVE_TOOLS.name().into(),
                WORKSPACE.name().into(),
            ]
        })
    }
    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        let tools = file_tools(ctx.service_key(WORKSPACE)?)
            .into_iter()
            .filter(|t| t.feature.as_str() == WORKSPACE_WRITE)
            .collect();
        miumiu_contracts::tool::install(&ctx, self.name(), tools)
    }
}
