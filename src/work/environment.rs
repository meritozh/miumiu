//! A durable intent owns one private checkout. Only a confirmed registration
//! and directory identity may be used by an execution or maintenance action.
use super::{context::put, store::NAMESPACE, WorkResult, WorkRuntime};
use crate::tools::{confinement::{Access, Confinement}, sandbox::Sandbox};
use miumiu_core::WorkId;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Component, Path, PathBuf},
    process::Stdio,
};

pub(super) const FILE_LIMIT: usize = 512 * 1024;
const OUTPUT_LIMIT: usize = 768 * 1024;

pub(super) fn validate(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.components().count() > 0,
        "expected relative checkout path"
    );
    for component in path.components() {
        let Component::Normal(s) = component else {
            anyhow::bail!("expected relative checkout path");
        };
        let text = s
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("UTF-8 path required"))?;
        // macOS may ignore Unicode format controls when looking up a filename.
        let folded: String = text.chars().filter(|c|!matches!(*c,'\u{200c}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{206a}'..='\u{206f}'|'\u{feff}')).collect();
        anyhow::ensure!(
            !folded.eq_ignore_ascii_case(".git")
                && !folded.to_ascii_lowercase().starts_with("git~"),
            "Git metadata is protected"
        );
    }
    Ok(())
}
pub(super) fn read(root: &File, path: &Path) -> anyhow::Result<Vec<u8>> {
    validate(path)?;
    read_file(crate::rooted_file::open_regular(root, path)?)
}
pub(super) fn read_file(f: File) -> anyhow::Result<Vec<u8>> {
    let meta = f.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.len() <= FILE_LIMIT as u64,
        "file type or size unsupported"
    );
    let mut bytes = Vec::new();
    f.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= FILE_LIMIT, "file grew past limit");
    Ok(bytes)
}
pub(super) fn write(root: &File, path: &Path, content: &[u8]) -> anyhow::Result<()> {
    validate(path)?;
    anyhow::ensure!(content.len() <= FILE_LIMIT, "write exceeds limit");
    crate::rooted_file::replace(root, path, content)
}
fn fingerprint(
    root: &File,
    path: &Path,
    remaining: usize,
    capture: Option<usize>,
) -> anyhow::Result<(u32, usize, blake3::Hash, Vec<u8>)> {
    validate(path)?;
    let mut f = crate::rooted_file::open_regular(root, path)?;
    let meta = f.metadata()?;
    let budget = capture.map_or(remaining, |limit| remaining.min(limit));
    anyhow::ensure!(
        meta.len() <= budget as u64,
        "{} exceeds remaining verification budget of {} bytes",
        path.display(),
        budget
    );
    let mut data = Vec::new();
    let mut size = 0;
    let mut hash = blake3::Hasher::new();
    let mut buf = [0u8; 32768];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n;
        anyhow::ensure!(
            size <= budget,
            "{} grew beyond verification budget",
            path.display()
        );
        hash.update(&buf[..n]);
        if capture.is_some() {
            data.extend_from_slice(&buf[..n]);
        }
    }
    Ok((meta.mode(), size, hash.finalize(), data))
}
pub use miumiu_contracts::work::CodingProject;
pub(super) fn resolve_coding_project(
    project: &mut CodingProject,
    sandbox: &Sandbox,
) -> anyhow::Result<()> {
    project.repository = sandbox.jail(
        project
            .repository
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF8 repo"))?,
    )?;
    let git = Git::new(sandbox, None)?;
    anyhow::ensure!(
        project.repository == git.path(&project.repository, "--show-toplevel")?,
        "select the repository root"
    );
    anyhow::ensure!(
        !project.base.is_empty()
            && project.base.len() <= 256
            && !project.base.starts_with('-')
            && !project.base.chars().any(char::is_control),
        "invalid Git base"
    );
    project.base = git.line(
        &project.repository,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{}^{{commit}}", project.base),
        ],
    )?;
    anyhow::ensure!(project.valid_resolved(), "invalid resolved base");
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Preparing,
    Ready,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentRecord {
    pub work: WorkId,
    pub id: String,
    pub directory: PathBuf,
    pub repository: PathBuf,
    pub common_git_dir: PathBuf,
    pub base: String,
    pub status: EnvironmentStatus,
    // dev/inode bind both the common repository and this checkout.
    common_identity: (u64, u64),
    identity: Option<(u64, u64)>,
    #[serde(default)]
    confirmed_version: Option<String>,
    /// Work-written files and explicitly declared validation inputs. Ignored
    /// inputs contribute hashes only; their contents are not copied to evidence.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(super) validation_inputs: std::collections::BTreeSet<String>,
}
fn ident(path: &Path) -> anyhow::Result<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        meta.is_dir() && path.canonicalize()? == path,
        "environment identity changed"
    );
    Ok((meta.dev(), meta.ino()))
}
/// Git as the daemon runs it on a coding Work's repository and checkout. What it
/// runs follows files a shell may have written (the repository's configuration
/// and attributes, a nested repository's own configuration), so it runs confined
/// as a shell is, with the checkout opened, and gets none of the daemon's
/// environment but `PATH` and `HOME`.
pub(super) struct Git {
    confinement: Confinement,
}

impl Git {
    /// Git confined to what a shell reaches, with `checkout` (a coding Work's
    /// worktree in the data root, which need not exist yet) opened.
    fn new(sandbox: &Sandbox, checkout: Option<&Path>) -> anyhow::Result<Self> {
        let confinement = sandbox.program_confinement(checkout.map(|checkout| (checkout, Access::ReadWrite)))?;
        Ok(Self { confinement })
    }

    pub(super) fn run(&self, cwd: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let mut cmd = self.confinement.blocking_command("git");
        for name in ["PATH", "HOME"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let out = cmd
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args([
                "--no-pager",
                "--no-replace-objects",
                "--no-optional-locks",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "submodule.recurse=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.fileMode=true",
                "-c",
                "diff.ignoreSubmodules=none",
            ])
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {} failed ({}): {}",
            args[0],
            out.status,
            String::from_utf8_lossy(&out.stderr[..out.stderr.len().min(4096)])
        );
        anyhow::ensure!(
            out.stdout.len() <= OUTPUT_LIMIT,
            "Git output exceeds evidence limit"
        );
        Ok(out.stdout)
    }

    fn line(&self, cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
        Ok(String::from_utf8(self.run(cwd, args)?)?
            .trim_end_matches('\n')
            .to_owned())
    }
    fn path(&self, cwd: &Path, arg: &str) -> anyhow::Result<PathBuf> {
        Ok(PathBuf::from(self.line(cwd, &["rev-parse", "--path-format=absolute", arg])?).canonicalize()?)
    }
    fn check_config(&self, repo: &Path) -> anyhow::Result<()> {
        let config = self.run(repo, &["config", "--null", "--name-only", "--list"])?;
        for key in config.split(|&b| b == 0) {
            let key = String::from_utf8_lossy(key).to_ascii_lowercase();
            anyhow::ensure!(
                !(key.starts_with("filter.")
                    || key.starts_with("diff.")
                        && (key.ends_with(".command") || key.ends_with(".textconv"))
                    || key.starts_with("extensions.partialclone")
                    || key == "core.alternaterefscommand"
                    || key.starts_with("remote.") && key.ends_with(".promisor")),
                "unsupported executable Git configuration: {key}"
            );
        }
        Ok(())
    }
}

impl EnvironmentRecord {
    /// Git for this checkout: confined, with the worktree opened.
    pub(super) fn git(&self, sandbox: &Sandbox) -> anyhow::Result<Git> {
        Git::new(sandbox, Some(&self.directory))
    }
    pub(super) fn check_confirmed(&self, sandbox: &Sandbox) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.confirmed_version.as_ref() == Some(&self.digest(sandbox)?),
            "checkout changed outside the confirmed work effects"
        );
        Ok(())
    }
    pub(super) fn confirm_effect(&mut self, sandbox: &Sandbox) -> anyhow::Result<()> {
        self.confirmed_version = Some(self.digest(sandbox)?);
        Ok(())
    }
    fn verify(&self, git: &Git) -> anyhow::Result<()> {
        anyhow::ensure!(
            Some(ident(&self.directory)?) == self.identity
                && ident(&self.common_git_dir)? == self.common_identity,
            "environment directory was replaced"
        );
        self.check_registration(git)
    }
    fn check_registration(&self, git: &Git) -> anyhow::Result<()> {
        anyhow::ensure!(
            git.path(&self.directory, "--git-common-dir")? == self.common_git_dir
                && git.path(&self.directory, "--show-toplevel")? == self.directory,
            "checkout no longer belongs to the recorded repository"
        );
        let listing = git.run(&self.repository, &["worktree", "list", "--porcelain", "-z"])?;
        let entry = format!("worktree {}", self.directory.display());
        anyhow::ensure!(
            listing
                .split(|&b| b == 0)
                .skip_while(|l| *l != entry.as_bytes())
                .take_while(|l| !l.is_empty())
                .any(|l| l == b"detached"),
            "detached worktree registration missing"
        );
        git.check_config(&self.directory)
    }
    pub(super) fn ensure_ready(&self, sandbox: &Sandbox) -> anyhow::Result<()> {
        self.ready(&self.git(sandbox)?)
    }
    fn ready(&self, git: &Git) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.status == EnvironmentStatus::Ready,
            "environment is {:?}",
            self.status
        );
        self.verify(git)
    }
}

impl WorkRuntime {
    pub fn environment(&self, work: WorkId) -> WorkResult<Option<EnvironmentRecord>> {
        self.store.get(&format!("environment/{work}"))
    }
    fn save_environment(&self, record: &EnvironmentRecord, revision: u64) -> WorkResult<()> {
        self.store.persist_intent(
            NAMESPACE,
            vec![put(
                format!("environment/{}", record.work),
                record,
                revision,
            )?],
        )
    }
    pub(super) fn prepare_environment(
        &self,
        work: WorkId,
        project: &CodingProject,
    ) -> anyhow::Result<EnvironmentRecord> {
        if let Some(features) = &self.host_features {
            anyhow::ensure!(
                features.contains_feature_id(crate::features::WORKSPACE_WRITE)
                    && features.contains_feature_id(crate::features::WORKSPACE_READ)
                    && (!project.shell
                        || features.contains_feature_id(crate::features::PROCESS_SHELL)),
                "current profile no longer grants coding capabilities"
            );
        }
        let mut resolved = project.clone();
        resolve_coding_project(&mut resolved, self.sandbox())?;
        anyhow::ensure!(
            &resolved == project,
            "bound repository identity has changed"
        );
        let key = format!("environment/{work}");
        let existing = self.store.get_rev::<EnvironmentRecord>(&key)?;
        let (mut record, rev) = match existing {
            Some((record, rev)) => {
                anyhow::ensure!(
                    record.repository == project.repository
                        && record.base == project.base
                        && record.work == work,
                    "bound project or base changed"
                );
                if record.status != EnvironmentStatus::Preparing {
                    let digest = record.digest(self.sandbox())?;
                    anyhow::ensure!(
                        record.confirmed_version.as_ref() == Some(&digest),
                        "checkout differs from its last confirmed effect; inspect and restore the recorded version before resuming"
                    );
                    return Ok(record);
                }
                (record, rev)
            }
            None => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.environment_root)?;
                let root = self.environment_root.canonicalize()?;
                let common = Git::new(self.sandbox(), None)?.path(&project.repository, "--git-common-dir")?;
                let id = uuid::Uuid::new_v4().to_string();
                let rec = EnvironmentRecord {
                    work,
                    directory: root.join(&id),
                    id,
                    repository: project.repository.clone(),
                    common_identity: ident(&common)?,
                    common_git_dir: common,
                    base: project.base.clone(),
                    status: EnvironmentStatus::Preparing,
                    identity: None,
                    confirmed_version: None,
                    validation_inputs: Default::default(),
                };
                self.save_environment(&rec, 0)?;
                (rec, 1)
            }
        };
        // The worktree need not exist yet: Git opens it, then creates it.
        let git = record.git(self.sandbox())?;
        anyhow::ensure!(
            git.path(&record.repository, "--git-common-dir")? == record.common_git_dir
                && ident(&record.common_git_dir)? == record.common_identity,
            "source repository changed"
        );
        git.check_config(&record.repository)?;
        if !record.directory.try_exists()? {
            git.run(
                &record.repository,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--",
                    record
                        .directory
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("non-UTF8 environment"))?,
                    &record.base,
                ],
            )?;
        }
        record.check_registration(&git)?;
        anyhow::ensure!(
            git.line(&record.directory, &["rev-parse", "HEAD"])? == record.base
                && git.run(
                    &record.directory,
                    &[
                        "status",
                        "--porcelain=v1",
                        "--ignored",
                        "--untracked-files=all"
                    ]
                )?
                .is_empty(),
            "incomplete or modified environment preparation"
        );
        record.identity = Some(ident(&record.directory)?);
        record.status = EnvironmentStatus::Ready;
        record.confirmed_version = Some(record.scan_tree(&git, false)?.0);
        self.save_environment(&record, rev)?;
        Ok(record)
    }
}

#[derive(Serialize)]
pub(super) struct CodeVersion {
    pub environment: String,
    pub base: String,
    pub head: String,
    pub digest: String,
    pub diff: String,
    pub staged_diff: String,
    pub files: std::collections::BTreeMap<String, String>,
    pub added_files: std::collections::BTreeMap<String, String>,
}
impl EnvironmentRecord {
    pub(super) fn root_handle(&self, sandbox: &Sandbox) -> anyhow::Result<std::fs::File> {
        self.open_root(&self.git(sandbox)?)
    }
    fn open_root(&self, git: &Git) -> anyhow::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        self.ready(git)?;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.directory)?;
        let meta = f.metadata()?;
        anyhow::ensure!(
            Some((meta.dev(), meta.ino())) == self.identity,
            "checkout replaced"
        );
        Ok(f)
    }
    pub(super) fn digest(&self, sandbox: &Sandbox) -> anyhow::Result<String> {
        Ok(self.scan_tree(&self.git(sandbox)?, false)?.0)
    }
    pub(super) fn version(&self, sandbox: &Sandbox) -> anyhow::Result<CodeVersion> {
        Ok(self
            .scan_tree(&self.git(sandbox)?, true)?
            .1
            .expect("full evidence requested"))
    }
    fn scan_tree(&self, git: &Git, include_evidence: bool) -> anyhow::Result<(String, Option<CodeVersion>)> {
        use base64::Engine as _;
        let root = self.open_root(git)?;
        let head = git.line(&self.directory, &["rev-parse", "HEAD"])?;
        let diff = String::from_utf8(git.run(
            &self.directory,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                &self.base,
                "--",
            ],
        )?)?;
        let staged_diff = String::from_utf8(git.run(
            &self.directory,
            &[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                &self.base,
                "--",
            ],
        )?)?;
        let flags = git.run(&self.directory, &["ls-files", "-v", "-z"])?;
        anyhow::ensure!(
            flags
                .split(|&b| b == 0)
                .all(|f| f.is_empty() || f.first() == Some(&b'H')),
            "index flags conceal working tree changes"
        );
        let list = git.run(
            &self.directory,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )?;
        let others = if include_evidence {
            git.run(
                &self.directory,
                &["ls-files", "--others", "--exclude-standard", "-z"],
            )?
        } else {
            Vec::new()
        };
        let added: std::collections::BTreeSet<_> = others
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .collect();
        let mut files = std::collections::BTreeMap::new();
        let mut added_bytes = 0;
        let mut added_files = std::collections::BTreeMap::new();
        let mut hasher = blake3::Hasher::new();
        let mut bytes = 0usize;
        for field in [&self.id, &self.base, &head, &diff, &staged_diff] {
            hasher.update(&(field.len() as u64).to_be_bytes());
            hasher.update(field.as_bytes());
        }
        anyhow::ensure!(
            self.validation_inputs.len() <= 8192,
            "too many validation inputs"
        );
        let mut checked = 0usize;
        for p in list
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .chain(self.validation_inputs.iter().map(|s| s.as_bytes()))
            .collect::<std::collections::BTreeSet<_>>()
        {
            anyhow::ensure!(checked < 8192, "too many source files to verify");
            checked += 1;
            let path = Path::new(std::str::from_utf8(p)?);
            validate(path)?;
            hasher.update(&(p.len() as u64).to_be_bytes());
            hasher.update(p);
            let meta = match std::fs::symlink_metadata(self.directory.join(path)) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if include_evidence {
                        files.insert(path.display().to_string(), "deleted".into());
                    }
                    hasher.update(b"absent");
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            const TOTAL: usize = 128 * 1024 * 1024;
            let (mode, len, hash, content) = if meta.file_type().is_symlink() {
                use std::os::unix::ffi::OsStrExt;
                anyhow::ensure!(
                    !self.validation_inputs.contains(path.to_str().unwrap()),
                    "validation input must be a regular file: {}",
                    path.display()
                );
                let content = std::fs::read_link(self.directory.join(path))?
                    .as_os_str()
                    .as_bytes()
                    .to_vec();
                (meta.mode(), content.len(), blake3::hash(&content), content)
            } else {
                fingerprint(
                    &root,
                    path,
                    TOTAL.saturating_sub(bytes),
                    (include_evidence && added.contains(p))
                        .then_some(OUTPUT_LIMIT.saturating_sub(added_bytes)),
                )?
            };
            bytes += len;
            anyhow::ensure!(
                bytes <= TOTAL,
                "source tree exceeds verification limit at {}",
                path.display()
            );
            hasher.update(&mode.to_be_bytes());
            hasher.update(hash.as_bytes());
            if include_evidence {
                files.insert(
                    path.display().to_string(),
                    format!("{mode:o}:{len}:{}", hash.to_hex()),
                );
                if added.contains(p) {
                    added_bytes += len;
                    anyhow::ensure!(
                        added_bytes <= OUTPUT_LIMIT,
                        "added files exceed evidence budget at {}",
                        path.display()
                    );
                    added_files.insert(
                        path.to_str().unwrap().to_owned(),
                        base64::engine::general_purpose::STANDARD.encode(content),
                    );
                }
            }
        }
        let digest = hasher.finalize().to_hex().to_string();
        if !include_evidence {
            return Ok((digest, None));
        }
        let version = CodeVersion {
            environment: self.id.clone(),
            base: self.base.clone(),
            head,
            digest: digest.clone(),
            diff,
            staged_diff,
            files,
            added_files,
        };
        anyhow::ensure!(
            serde_json::to_vec(&version)?.len() <= OUTPUT_LIMIT,
            "change evidence exceeds limit"
        );
        Ok((digest, Some(version)))
    }
}
