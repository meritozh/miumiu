//! A durable intent owns one private checkout. Only a confirmed registration
//! and directory identity may be used by an execution or maintenance action.
use super::{
    context::put, store::NAMESPACE, ContentKind, ContentRecord, WorkError, WorkResource,
    WorkResult, WorkRuntime,
};
use crate::tools::sandbox::Sandbox;
use miumiu_core::WorkId;
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const OUTPUT_LIMIT: usize = 768 * 1024;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingProject {
    pub repository: PathBuf,
    #[serde(default = "head")]
    pub base: String,
    #[serde(default)]
    pub shell: bool,
}
fn head() -> String {
    "HEAD".into()
}
impl CodingProject {
    pub(super) fn resolve(&mut self, sandbox: &Sandbox) -> anyhow::Result<()> {
        self.repository = sandbox.jail(
            self.repository
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF8 repo"))?,
        )?;
        anyhow::ensure!(
            self.repository == git_path(&self.repository, "--show-toplevel")?,
            "select the repository root"
        );
        anyhow::ensure!(
            !self.base.is_empty()
                && self.base.len() <= 256
                && !self.base.starts_with('-')
                && !self.base.chars().any(char::is_control),
            "invalid Git base"
        );
        self.base = line(
            &self.repository,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{}^{{commit}}", self.base),
            ],
        )?;
        anyhow::ensure!(self.valid_resolved(), "invalid resolved base");
        Ok(())
    }
    pub(super) fn authorize_chat(&self, text: &str) -> anyhow::Result<()> {
        let repo = self
            .repository
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("UTF-8 repo required"))?;
        let verb = if self.shell {
            "修改并运行测试"
        } else {
            "修改文件"
        };
        let en = if self.shell {
            "edit and run tests"
        } else {
            "edit files"
        };
        let base = if self.base == "HEAD" || self.base.is_empty() {
            String::new()
        } else {
            format!(" @{}", self.base)
        };
        let line = text
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(['。', '.'])
            .trim();
        anyhow::ensure!(line==format!("在 {repo}{base} {verb}") || line==format!("请在 {repo}{base} {verb}") || line == format!("{en} in {repo}{base}"),
            "coding authority needs the human's exact project, base and actions in the first line; ask for ‘在 {repo}{base} {verb}’ followed by the task, or use the desktop coding form");
        Ok(())
    }
    pub(super) fn valid_resolved(&self) -> bool {
        self.repository.is_absolute()
            && matches!(self.base.len(), 40 | 64)
            && self.base.bytes().all(|c| c.is_ascii_hexdigit())
    }
    pub(crate) fn from_resources(resources: &[WorkResource]) -> Option<&Self> {
        resources.iter().find_map(|r| {
            if let WorkResource::CodingProject(p) = r {
                Some(p)
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Preparing,
    Ready,
    Archived,
    Cleaning,
    Cleaned,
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
pub(super) fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    // Repo discovery, config and object locations must not come from a
    // daemon's inherited Git command environment.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(cwd)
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    use std::os::unix::process::CommandExt as _;
    use std::time::{Duration, Instant};
    let mut child = cmd.process_group(0).spawn()?;
    let mut stdout = child.stdout.take().expect("Git stdout");
    let mut stderr = child.stderr.take().expect("Git stderr");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut output = Vec::new();
    let mut diagnostic = Vec::new();
    let result = (|| -> anyhow::Result<std::process::ExitStatus> {
        use std::os::fd::AsRawFd as _;
        let mut pipes = [stdout.as_raw_fd(), stderr.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let mut buffer = [0u8; 8192];
        while pipes.iter().any(|p| p.fd >= 0) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            anyhow::ensure!(!remaining.is_zero(), "Git operation timed out");
            // SAFETY: both descriptors remain owned here. A negative fd is ignored by poll.
            let n = unsafe { libc::poll(pipes.as_mut_ptr(), 2, remaining.as_millis() as i32) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.into());
            }
            for (ix, pipe) in pipes.iter_mut().enumerate().filter(|(_, p)| p.revents != 0) {
                let stream: &mut dyn Read = if ix == 0 { &mut stdout } else { &mut stderr };
                let bytes = stream.read(&mut buffer)?;
                if bytes == 0 {
                    pipe.fd = -1;
                    continue;
                }
                if ix == 0 {
                    anyhow::ensure!(
                        output.len() + bytes <= OUTPUT_LIMIT,
                        "Git output exceeds evidence limit"
                    );
                    output.extend_from_slice(&buffer[..bytes]);
                } else {
                    diagnostic.extend_from_slice(&buffer[..bytes.min(4096 - diagnostic.len())]);
                }
            }
        }
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            anyhow::ensure!(Instant::now() < deadline, "Git operation timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    })();
    if result.is_err() {
        // The child has not been reaped on this path, so its group id is still reserved.
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = child.wait();
    }
    let status = result?;
    anyhow::ensure!(
        status.success(),
        "git {} failed ({status}): {}",
        args[0],
        String::from_utf8_lossy(&diagnostic)
    );
    Ok(output)
}

fn line(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    Ok(String::from_utf8(git(cwd, args)?)?
        .trim_end_matches('\n')
        .to_owned())
}
fn git_path(cwd: &Path, arg: &str) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(line(cwd, &["rev-parse", "--path-format=absolute", arg])?).canonicalize()?)
}
fn controlled_config(repo: &Path) -> anyhow::Result<()> {
    let config = git(repo, &["config", "--null", "--name-only", "--list"])?;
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

impl EnvironmentRecord {
    pub(super) fn check_confirmed(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.confirmed_version.as_ref() == Some(&self.version()?.digest),
            "checkout changed outside the confirmed work effects"
        );
        Ok(())
    }
    pub(super) fn confirm_effect(&mut self) -> anyhow::Result<()> {
        self.confirmed_version = Some(self.version()?.digest);
        Ok(())
    }
    pub(super) fn verify(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            Some(ident(&self.directory)?) == self.identity
                && ident(&self.common_git_dir)? == self.common_identity,
            "environment directory was replaced"
        );
        self.check_registration()
    }
    fn check_registration(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            git_path(&self.directory, "--git-common-dir")? == self.common_git_dir
                && git_path(&self.directory, "--show-toplevel")? == self.directory,
            "checkout no longer belongs to the recorded repository"
        );
        let listing = git(&self.repository, &["worktree", "list", "--porcelain", "-z"])?;
        let entry = format!("worktree {}", self.directory.display());
        anyhow::ensure!(
            listing
                .split(|&b| b == 0)
                .skip_while(|l| *l != entry.as_bytes())
                .take_while(|l| !l.is_empty())
                .any(|l| l == b"detached"),
            "detached worktree registration missing"
        );
        controlled_config(&self.directory)
    }
    pub(super) fn ensure_ready(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.status == EnvironmentStatus::Ready,
            "environment is {:?}",
            self.status
        );
        self.verify()
    }
}

impl WorkRuntime {
    pub fn environment(&self, work: WorkId) -> WorkResult<Option<EnvironmentRecord>> {
        Ok(self
            .engine
            .store
            .get(&format!("environment/{work}"))?
            .map(|s| s.value))
    }
    fn save_environment(&self, record: &EnvironmentRecord, revision: u64) -> WorkResult<()> {
        self.engine.store.persist_intent(
            NAMESPACE,
            vec![put(
                format!("environment/{}", record.work),
                record,
                revision,
            )?],
            true,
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
        resolved.resolve(self.sandbox())?;
        anyhow::ensure!(
            &resolved == project,
            "bound repository identity has changed"
        );
        let key = format!("environment/{work}");
        let existing = self.engine.store.get::<EnvironmentRecord>(&key)?;
        let (mut record, rev) = match existing {
            Some(s) => {
                anyhow::ensure!(
                    s.value.repository == project.repository
                        && s.value.base == project.base
                        && s.value.work == work,
                    "bound project or base changed"
                );
                if s.value.status != EnvironmentStatus::Preparing {
                    let mut env = s.value;
                    let archived = env.status == EnvironmentStatus::Archived;
                    if archived {
                        env.status = EnvironmentStatus::Ready;
                    }
                    let version = env.version()?;
                    let legacy = env.confirmed_version.is_none();
                    anyhow::ensure!(
                        env.confirmed_version.as_ref() == Some(&version.digest)
                            || (legacy && version.head == env.base && version.diff.is_empty()
                                && version.staged_diff.is_empty() && version.added_files.is_empty()
                                && git(&env.directory, &["status", "--porcelain", "--untracked-files=all"])?.is_empty()),
                        "checkout differs from its last confirmed effect; inspect and restore the recorded version before resuming"
                    );
                    if archived || legacy {
                        env.confirmed_version = Some(version.digest);
                        self.save_environment(&env, s.revision)?;
                    }
                    return Ok(env);
                }
                (s.value, s.revision)
            }
            None => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.environment_root)?;
                let root = self.environment_root.canonicalize()?;
                let common = git_path(&project.repository, "--git-common-dir")?;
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
        anyhow::ensure!(
            git_path(&record.repository, "--git-common-dir")? == record.common_git_dir
                && ident(&record.common_git_dir)? == record.common_identity,
            "source repository changed"
        );
        controlled_config(&record.repository)?;
        if !record.directory.try_exists()? {
            git(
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
        record.check_registration()?;
        anyhow::ensure!(
            line(&record.directory, &["rev-parse", "HEAD"])? == record.base
                && git(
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
        record.confirmed_version = Some(record.version()?.digest);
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
    pub(super) fn root_handle(&self) -> anyhow::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        self.ensure_ready()?;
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
    pub(super) fn version(&self) -> anyhow::Result<CodeVersion> {
        use base64::Engine as _;
        let root = self.root_handle()?;
        let head = line(&self.directory, &["rev-parse", "HEAD"])?;
        let diff = String::from_utf8(git(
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
        let staged_diff = String::from_utf8(git(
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
        let flags = git(&self.directory, &["ls-files", "-v", "-z"])?;
        anyhow::ensure!(
            flags
                .split(|&b| b == 0)
                .all(|f| f.is_empty() || f.first() == Some(&b'H')),
            "index flags conceal working tree changes"
        );
        let list = git(
            &self.directory,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )?;
        let others = git(
            &self.directory,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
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
        for p in list
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .chain(self.validation_inputs.iter().map(|s| s.as_bytes()))
            .collect::<std::collections::BTreeSet<_>>()
        {
            anyhow::ensure!(files.len() < 8192, "too many source files to verify");
            let path = Path::new(std::str::from_utf8(p)?);
            super::environment_files::validate(path)?;
            hasher.update(&(p.len() as u64).to_be_bytes());
            hasher.update(p);
            let meta = match std::fs::symlink_metadata(self.directory.join(path)) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    files.insert(path.display().to_string(), "deleted".into());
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
                super::environment_files::fingerprint(
                    &root,
                    path,
                    TOTAL.saturating_sub(bytes),
                    added
                        .contains(p)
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
        let version = CodeVersion {
            environment: self.id.clone(),
            base: self.base.clone(),
            head,
            digest: hasher.finalize().to_hex().to_string(),
            diff,
            staged_diff,
            files,
            added_files,
        };
        anyhow::ensure!(
            serde_json::to_vec(&version)?.len() <= OUTPUT_LIMIT,
            "change evidence exceeds limit"
        );
        Ok(version)
    }
}

impl super::engine::WorkEngine {
    pub(super) fn maintain_environment(&self, work: WorkId, clean: bool) -> WorkResult<()> {
        let key = format!("environment/{work}");
        let stored = self.store.require::<EnvironmentRecord>(&key)?;
        let mut env = stored.value;
        let mut rev = stored.revision;
        let mut persist = |r: &EnvironmentRecord| -> WorkResult<()> {
            self.store
                .persist_intent(NAMESPACE, vec![put(key.clone(), r, rev)?], true)?;
            rev += 1;
            Ok(())
        };
        let step = (|| -> anyhow::Result<()> {
            if !clean {
                if env.status == EnvironmentStatus::Archived {
                    return Ok(());
                }
                env.ensure_ready()?;
                env.status = EnvironmentStatus::Archived;
                persist(&env)?;
                return Ok(());
            }
            if env.status == EnvironmentStatus::Cleaned {
                return Ok(());
            }
            anyhow::ensure!(
                matches!(
                    env.status,
                    EnvironmentStatus::Archived | EnvironmentStatus::Cleaning
                ),
                "archive this environment before cleanup"
            );
            if env.directory.try_exists()? {
                env.verify()?;
                anyhow::ensure!(
                    git(
                        &env.directory,
                        &[
                            "status",
                            "--porcelain=v1",
                            "--untracked-files=all",
                            "--ignored"
                        ]
                    )?
                    .is_empty(),
                    "checkout has tracked, untracked, or ignored changes"
                );
                // Removing a worktree drops its private HEAD reflog as well as HEAD.
                let history = line(&env.directory, &["reflog", "show", "--format=%H", "HEAD"])?;
                let head = line(&env.directory, &["rev-parse", "HEAD"])?;
                let mut revisions = vec!["rev-list", "--max-count=1", &head];
                revisions.extend(history.lines());
                revisions.extend(["--not", "--glob=refs/*", &env.base, "--"]);
                anyhow::ensure!(
                    git(&env.repository, &revisions)?.is_empty(),
                    "detached commits require a retained ref"
                );
                // Refuse a rewritten index which could conceal files from status.
                let flags = git(&env.directory, &["ls-files", "-v", "-z"])?;
                anyhow::ensure!(
                    flags
                        .split(|&b| b == 0)
                        .all(|f| f.is_empty() || f.first() == Some(&b'H')),
                    "index flags hide modifications"
                );
                if env.status == EnvironmentStatus::Archived {
                    env.status = EnvironmentStatus::Cleaning;
                    persist(&env)?;
                }
                git(
                    &env.repository,
                    &[
                        "worktree",
                        "remove",
                        "--",
                        env.directory
                            .to_str()
                            .ok_or_else(|| anyhow::anyhow!("non-UTF8 checkout"))?,
                    ],
                )?;
            } else {
                anyhow::ensure!(
                    env.status == EnvironmentStatus::Cleaning,
                    "archived checkout is missing"
                );
            }
            let registration = git(&env.repository, &["worktree", "list", "--porcelain", "-z"])?;
            anyhow::ensure!(
                !registration
                    .split(|&b| b == 0)
                    .any(|p| p == format!("worktree {}", env.directory.display()).as_bytes())
                    && !env.directory.try_exists()?,
                "removal requires reconciliation"
            );
            env.status = EnvironmentStatus::Cleaned;
            persist(&env)?;
            Ok(())
        })();
        step.map_err(|e| WorkError::Rejected(e.to_string()))
    }
}

impl WorkRuntime {
    /// Optional local copy. MMDB still owns the original and its version.
    pub(super) fn local_artifact(
        &self,
        work: WorkId,
        record: &ContentRecord,
        body: &[u8],
    ) -> anyhow::Result<PathBuf> {
        use std::io::Write;
        anyhow::ensure!(
            record.work_id == Some(work) && matches!(record.kind, ContentKind::Artifact { .. }),
            "work artifact required"
        );
        let dir = self
            .environment_root
            .join("artifacts")
            .join(work.to_string());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        anyhow::ensure!(
            dir.canonicalize()? == dir,
            "artifact directory identity changed"
        );
        let path = dir.join(format!("{}.txt", record.sha256));
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        tmp.write_all(body)?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => std::fs::File::open(&dir)?.sync_all()?,
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                use std::os::unix::fs::OpenOptionsExt;
                let existing = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&path)?;
                anyhow::ensure!(existing.metadata()?.is_file(), "artifact path was replaced");
                let mut contents = Vec::new();
                existing
                    .take(body.len() as u64 + 1)
                    .read_to_end(&mut contents)?;
                anyhow::ensure!(contents == body, "local artifact copy was changed");
            }
            Err(e) => return Err(e.into()),
        }
        Ok(path)
    }
}
