//! A backend can enumerate and read UTF-8 blobs from one pinned Git tree.
//! The working copy, Git metadata, symlinks and submodule checkouts are never mounted.
//! Git runs without the daemon environment and with bounded time and output; its
//! whole process group is killed when it overruns either bound.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    time::timeout,
};

const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const TREE_LIMIT: usize = 4 * 1024 * 1024;
const BLOB_LIMIT: usize = 2 * 1024 * 1024;
const TEXT_LIMIT: usize = 24 * 1024;

async fn git(workspace: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "en_US.UTF-8")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0)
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

async fn output(mut command: Command, limit: usize) -> Result<Vec<u8>> {
    let mut child = command.spawn().context("cannot start local executable")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing process output")?
        .take(limit as u64 + 1);
    let mut result = Vec::new();
    let read = timeout(GIT_TIMEOUT, async {
        stdout.read_to_end(&mut result).await?;
        ensure!(result.len() <= limit, "local command exceeds output limit");
        ensure!(child.wait().await?.success(), "local command failed");
        Ok(())
    })
    .await;
    if !matches!(read, Ok(Ok(()))) {
        kill_group(&child);
        let _ = child.kill().await;
    }
    read.context("local command timed out")??;
    Ok(result)
}

fn kill_group(child: &Child) {
    if let Some(id) = child.id() {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(id as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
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
impl crate::tools::types::ToolHandler for PinnedRead {
    async fn execute(
        &self,
        input: &Value,
        context: &crate::tools::types::ToolInvocationContext,
    ) -> Result<Value> {
        ensure!(!context.stopped(), "read cancelled");
        self.checkout.tool(self.name, input).await
    }
}

pub(crate) async fn snapshot(
    path: &Path,
    revision: &str,
    scope: crate::features::FeatureScopeId,
    features: &crate::features::FeatureSnapshot,
) -> Result<crate::tools::registry::ToolSetSnapshot> {
    use crate::tools::types::{Tool, ToolEffectContract};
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
        let tool = Tool {
            name: name.into(),
            description: description.into(),
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            output_schema: json!({"type":"object"}),
            feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ)?,
            effect: ToolEffectContract::read_only().with_concurrent_reads(),
            distillable: false,
            handler: std::sync::Arc::new(PinnedRead {
                name,
                checkout: checkout.clone(),
            }),
        };
        registrations.push(registry.register_scoped(scope, tool)?);
    }
    let snapshot = registry.snapshot(scope, features);
    ensure!(
        snapshot.list_tools().len() == 2,
        "pinned Git read access unavailable"
    );
    Ok(snapshot)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{fs, process::Command};

    /// Isolated like the runner, so a hook's GIT_DIR or GIT_INDEX_FILE and
    /// the user's Git config never reach the fixture. Other tests build their
    /// checkouts with it too.
    pub(crate) fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(cwd)
            .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"])
            .args(["-c", "user.name=local", "-c", "user.email=test@invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A repository whose working copy has moved on from its pinned commit.
    fn repository() -> (tempfile::TempDir, PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("README.md"), "pinned\n").unwrap();
        fs::write(root.join("src/lib.rs"), "fn main() {}\n").unwrap();
        std::os::unix::fs::symlink("README.md", root.join("alias")).unwrap();
        git(&root, &["add", "README.md", "src/lib.rs", "alias"]);
        git(&root, &["commit", "-qm", "base"]);
        let commit = git(&root, &["rev-parse", "HEAD"]);
        fs::write(root.join("README.md"), "edited\n").unwrap();
        fs::write(root.join("untracked.txt"), "local\n").unwrap();
        (dir, root, commit)
    }

    #[tokio::test]
    async fn reads_regular_blobs_of_the_pinned_commit_only() {
        let (_dir, root, commit) = repository();
        let checkout = Checkout::open(&root).await.unwrap();
        assert_eq!(checkout.commit, commit);

        let listed = checkout.tool("list_files", &json!({})).await.unwrap();
        let paths: Vec<_> = listed["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["README.md", "src/lib.rs"]);
        let scoped = checkout
            .tool("list_files", &json!({"prefix": "src/"}))
            .await
            .unwrap();
        assert_eq!(scoped["files"][0]["path"], "src/lib.rs");
        assert_eq!(scoped["files"].as_array().unwrap().len(), 1);

        let page = checkout
            .tool("read_file", &json!({"path": "README.md"}))
            .await
            .unwrap();
        assert_eq!(page["text"], "pinned\n");
        assert_eq!(page["commit"], commit.as_str());
        assert!(checkout
            .tool("read_file", &json!({"path": "alias"}))
            .await
            .is_err());
        assert!(checkout
            .tool("read_file", &json!({"path": "untracked.txt"}))
            .await
            .is_err());
        assert!(checkout
            .tool("write_file", &json!({"path": "README.md"}))
            .await
            .is_err());

        let (pinned, blob, text) = checkout.evidence("README.md").await.unwrap();
        assert_eq!((pinned.as_str(), text.as_str()), (commit.as_str(), "pinned\n"));
        assert_eq!(page["blob"], blob.as_str());
    }

    #[tokio::test]
    async fn opens_only_a_checkout_root_at_the_admitted_revision() {
        let (_dir, root, commit) = repository();
        assert!(Checkout::open(&root.join("src")).await.is_err());

        let scope = crate::features::FeatureScopeId::GLOBAL;
        let features = crate::features::standard_snapshot();
        let tools = snapshot(&root, &commit, scope, &features).await.unwrap();
        let mut names: Vec<_> = tools.list_tools().into_iter().map(|t| t.name).collect();
        names.sort();
        assert_eq!(names, ["list_files", "read_file"]);

        git(&root, &["commit", "-qam", "moved"]);
        assert!(snapshot(&root, &commit, scope, &features).await.is_err());
    }
}
