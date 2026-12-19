//! Child processes run under macOS `sandbox-exec`. A profile in its language
//! (SBPL) bounds the files a process and its descendants may read and write.
//! This module owns that language, the launcher and the probe that decides
//! whether the launcher works; which paths a profile denies or opens is the
//! sandbox's policy (`sandbox.rs`).
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Where macOS keeps the launcher.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Whether this host can start confined processes, settled once at startup.
/// Without a working launcher nothing that would run confined runs at all.
#[derive(Clone, Debug)]
pub struct ProcessPolicy {
    /// The launcher, when it confines processes here.
    launcher: Option<PathBuf>,
}

impl Default for ProcessPolicy {
    /// The system launcher, taken to work without a probe. A missing or
    /// broken launcher still runs nothing: the spawn fails, or `sandbox-exec`
    /// exits before it starts the program.
    fn default() -> Self {
        Self { launcher: Some(PathBuf::from(SANDBOX_EXEC)) }
    }
}

impl ProcessPolicy {
    /// Runs `launcher` once with a profile that allows everything; it is used
    /// only if that run succeeds.
    pub async fn probe(launcher: PathBuf) -> Self {
        let mut command = tokio::process::Command::new(&launcher);
        command
            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let works = matches!(
            tokio::time::timeout(Duration::from_secs(5), command.status()).await,
            Ok(Ok(status)) if status.success()
        );
        Self { launcher: works.then_some(launcher) }
    }

    /// Whether confined processes can run here.
    pub fn confines(&self) -> bool {
        self.launcher.is_some()
    }

    pub(crate) fn launcher(&self) -> anyhow::Result<&Path> {
        self.launcher
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("process confinement unavailable"))
    }
}

/// File access a profile rule names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
    ReadWrite,
}

impl Access {
    fn operations(self) -> &'static str {
        match self {
            Access::Read => "file-read*",
            Access::Write => "file-write*",
            Access::ReadWrite => "file-read* file-write*",
        }
    }

    pub(crate) fn reads(self) -> bool {
        matches!(self, Access::Read | Access::ReadWrite)
    }
}

/// A profile being written: everything allowed, then each rule in order. For
/// the same operation on the same path the rule written last wins.
pub(crate) struct Profile {
    text: String,
}

impl Profile {
    pub(crate) fn allowing_default() -> Self {
        Self { text: "(version 1)\n(allow default)\n".into() }
    }

    /// Denies `access` to `path` and everything under it (or the file itself).
    pub(crate) fn deny(&mut self, access: Access, path: &Path) -> anyhow::Result<()> {
        self.rule("deny", access.operations(), "subpath", path)
    }

    /// Allows `access` to `path` and everything under it.
    pub(crate) fn allow(&mut self, access: Access, path: &Path) -> anyhow::Result<()> {
        self.rule("allow", access.operations(), "subpath", path)
    }

    /// Allows reading the metadata of `path` itself, not of what it contains:
    /// what `cd`, `realpath` and tools that walk up from their directory need
    /// of the ancestors of an opened directory.
    pub(crate) fn allow_metadata(&mut self, path: &Path) -> anyhow::Result<()> {
        self.rule("allow", "file-read-metadata", "literal", path)
    }

    pub(crate) fn confine(self, launcher: &Path) -> Confinement {
        Confinement { launcher: launcher.to_path_buf(), profile: self.text }
    }

    // The kernel matches canonical paths only, so a path given through a
    // symlink (macOS `/var` for `/private/var`) would match nothing; callers
    // pass canonical paths, and anything that is not even absolute is refused.
    fn rule(&mut self, action: &str, operations: &str, filter: &str, path: &Path) -> anyhow::Result<()> {
        let text = path.to_str().ok_or_else(|| {
            anyhow::anyhow!("path {} is not UTF-8 and cannot go into a sandbox profile", path.display())
        })?;
        anyhow::ensure!(
            path.is_absolute() && !text.chars().any(|c| c == '"' || c == '\\' || c.is_control()),
            "path {text:?} cannot go into a sandbox profile"
        );
        writeln!(self.text, "({action} {operations} ({filter} \"{text}\"))").expect("writing to a String");
        Ok(())
    }
}

/// The launcher and profile a child process starts under, with an empty
/// environment. Only `Sandbox` builds one.
#[derive(Clone, Debug)]
pub struct Confinement {
    launcher: PathBuf,
    profile: String,
}

impl Confinement {
    /// The profile text, as the launcher receives it.
    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// A command that starts `program` confined: the launcher with the
    /// profile, then `program`, which the caller gives its arguments.
    pub fn command(&self, program: impl AsRef<OsStr>) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.launcher);
        command.arg("-p").arg(&self.profile).arg(program).env_clear();
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_probe_keeps_a_launcher_only_when_it_runs_a_program() {
        assert!(ProcessPolicy::probe(PathBuf::from(SANDBOX_EXEC)).await.confines());
        let missing = ProcessPolicy::probe(PathBuf::from("/nonexistent/sandbox-exec")).await;
        assert!(!missing.confines());
        assert_eq!(missing.launcher().unwrap_err().to_string(), "process confinement unavailable");
        let failing = ProcessPolicy::probe(PathBuf::from("/usr/bin/false")).await;
        assert!(!failing.confines());
    }

    #[test]
    fn a_path_the_profile_language_cannot_hold_is_refused() {
        let mut profile = Profile::allowing_default();
        for path in ["/tmp/quote\"d", "/tmp/back\\slash", "/tmp/new\nline", "relative/path"] {
            let error = profile.deny(Access::ReadWrite, Path::new(path)).unwrap_err();
            assert!(error.to_string().contains("cannot go into a sandbox profile"), "{error}");
        }
        profile.deny(Access::Write, Path::new("/tmp/fine")).unwrap();
        profile.allow_metadata(Path::new("/tmp")).unwrap();
        assert_eq!(
            profile.confine(Path::new(SANDBOX_EXEC)).profile(),
            "(version 1)\n(allow default)\n(deny file-write* (subpath \"/tmp/fine\"))\n(allow file-read-metadata (literal \"/tmp\"))\n"
        );
    }
}
