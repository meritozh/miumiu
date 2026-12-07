//! A backend can enumerate and read UTF-8 blobs from one pinned Git tree.
//! The working copy, Git metadata, symlinks and submodule checkouts are never mounted.
use super::process::{command, output};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const TREE_LIMIT: usize = 4 * 1024 * 1024;
const BLOB_LIMIT: usize = 2 * 1024 * 1024;
const TEXT_LIMIT: usize = 24 * 1024;

async fn git(workspace: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    let mut cmd = command(Path::new("/usr/bin/git"), workspace);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args);
    output(cmd, limit).await
}

pub(crate) struct Checkout {
    pub root: PathBuf,
    pub commit: String,
    entries: BTreeMap<String, (String, usize)>,
}

impl Checkout {
    pub async fn open(path: &Path) -> Result<Self> {
        let root = path.canonicalize().context("checkout not found")?;
        let resolved = git(
            &root,
            &["rev-parse", "--show-toplevel", "HEAD^{commit}"],
            8192,
        )
        .await?;
        let resolved = std::str::from_utf8(&resolved)?;
        let (reported, commit) = resolved
            .trim_end_matches('\n')
            .rsplit_once('\n')
            .context("invalid checkout identity")?;
        ensure!(
            Path::new(reported).canonicalize()? == root,
            "workspace must be a Git checkout root"
        );
        ensure!(valid_oid(commit), "invalid Git commit identity");
        let tree = git(&root, &["ls-tree", "-lrz", commit], TREE_LIMIT).await?;
        let mut entries = BTreeMap::new();
        for row in tree.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let Ok(row) = std::str::from_utf8(row) else {
                continue;
            };
            let (header, name) = row.split_once('\t').context("invalid Git tree")?;
            let parts: Vec<_> = header.split_ascii_whitespace().collect();
            if parts.len() == 4
                && matches!(parts[0], "100644" | "100755")
                && parts[1] == "blob"
                && valid_oid(parts[2])
            {
                entries.insert(name.to_owned(), (parts[2].to_owned(), parts[3].parse()?));
            }
        }
        Ok(Self {
            root,
            commit: commit.into(),
            entries,
        })
    }

    pub async fn evidence(&self, path: &str) -> Result<(String, String, String)> {
        let (oid, size) = self
            .entries
            .get(path)
            .context("evidence not in authorized Git tree")?;
        ensure!(*size <= 64 * 1024, "evidence exceeds size limit");
        let bytes = git(&self.root, &["cat-file", "blob", oid], *size).await?;
        ensure!(bytes.len() == *size, "evidence size changed");
        let text = String::from_utf8(bytes).context("evidence must be UTF-8")?;
        Ok((self.commit.clone(), oid.clone(), text))
    }

    pub async fn tool(&self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "list_files" => {
                let after = args["after"].as_str().unwrap_or("");
                let prefix = args["prefix"].as_str().unwrap_or("");
                let mut files = self
                    .entries
                    .range::<String, _>((
                        std::ops::Bound::Excluded(after.to_owned()),
                        std::ops::Bound::Unbounded,
                    ))
                    .filter(|(path, _)| path.starts_with(prefix))
                    .take(129)
                    .map(|(path, (_, bytes))| json!({"path":path,"bytes":bytes}))
                    .collect::<Vec<_>>();
                let more = files.len() > 128;
                files.truncate(128);
                Ok(json!({"commit":self.commit,"files":files,"more":more}))
            }
            "read_file" => {
                let path = args["path"]
                    .as_str()
                    .context("expected a path from list_files")?;
                let (oid, size) = self
                    .entries
                    .get(path)
                    .context("file absent in authorized checkout")?;
                ensure!(*size <= BLOB_LIMIT, "file exceeds review size limit");
                let bytes = git(&self.root, &["cat-file", "blob", oid], *size).await?;
                ensure!(bytes.len() == *size, "blob size changed");
                let text = std::str::from_utf8(&bytes).context("file is not UTF-8 text")?;
                let offset = usize::try_from(args["offset"].as_u64().unwrap_or(0))?;
                ensure!(text.is_char_boundary(offset), "invalid byte offset");
                let mut end = offset.saturating_add(TEXT_LIMIT).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                Ok(
                    json!({"commit":self.commit,"path":path,"blob":oid,"offset":offset,"text":&text[offset..end],
                          "next_offset":(end < text.len()).then_some(end)}),
                )
            }
            _ => anyhow::bail!("tool outside read-only grant"),
        }
    }
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit())
}

struct PinnedRead {
    name: &'static str,
    checkout: std::sync::Arc<Checkout>,
}

#[async_trait::async_trait]
impl miumiu_contracts::tool::NativeHandler for PinnedRead {
    async fn execute(
        &self,
        input: &Value,
        stopped: &miumiu_contracts::tool::Stopped<'_>,
    ) -> Result<Value> {
        ensure!(!stopped(), "read cancelled");
        self.checkout.tool(self.name, input).await
    }
}

pub(crate) async fn snapshot(
    path: &Path,
    revision: &str,
    scope: crate::features::FeatureScopeId,
    features: &crate::features::FeatureSnapshot,
) -> Result<crate::tools::registry::ToolSetSnapshot> {
    use miumiu_contracts::tool::{MemoryExposureContract, NativeTool, ToolEffectContract};
    let checkout = std::sync::Arc::new(Checkout::open(path).await?);
    ensure!(
        checkout.commit == revision,
        "checkout moved after admission"
    );
    let registry = crate::tools::registry::ToolRegistry::new();
    let mut registrations = Vec::new();
    for (name, description, properties, required) in [
        (
            "list_files",
            "List regular files in the pinned revision. Use after to continue.",
            json!({"prefix":{"type":"string"},"after":{"type":"string"}}),
            json!([]),
        ),
        (
            "read_file",
            "Read a UTF-8 blob from the pinned revision. Continue at next_offset.",
            json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":0}}),
            json!(["path"]),
        ),
    ] {
        let tool = NativeTool {
            name: name.into(),
            description: description.into(),
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            output_schema: json!({"type":"object"}),
            feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ)?,
            effect: ToolEffectContract::read_only().with_concurrent_reads(),
            memory_exposure: MemoryExposureContract::none(),
            handler: std::sync::Arc::new(PinnedRead {
                name,
                checkout: checkout.clone(),
            }),
        };
        registrations.push(registry.register_scoped(scope, crate::tools::native::bind(tool))?);
    }
    let snapshot = registry.snapshot(scope, features);
    ensure!(
        snapshot.list_tools().len() == 2,
        "pinned Git read access unavailable"
    );
    Ok(snapshot)
}
