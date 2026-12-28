use crate::rooted_file;
use crate::tools::confinement::{Access, Confinement, ProcessPolicy, Profile};
use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use miumiu_contracts::workspace::SandboxLimits;

/// Workspace jail and process confinement. All file-tool paths must canonicalize to a
/// descendant of `root`. Symlinks that escape the root are rejected, and so is any path
/// under a protected directory (MiuMiu's data root and credential stores), even when it
/// lies inside the workspace, unless it lies in an exempt directory (the default
/// workspace in the data root): the deepest of these entries that holds a path decides.
/// The same entries, each protected one with its `Protection`, make the `sandbox-exec`
/// profiles child processes run under.
pub struct Sandbox {
    root: PathBuf,
    directory: std::fs::File,
    limits: SandboxLimits,
    policy: Arc<Policy>,
}

/// What a protected path holds, which decides what a confined process may do there.
/// File tools refuse every protected path alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    /// The daemon's own data, its whole data root: no confined process reads or
    /// writes it, an external agent's neither.
    DaemonOwned,
    /// The owner's credentials: a shell neither reads nor writes them. An external
    /// agent is not kept out of them: it reads its own login (`~/.codex`, `~/.gemini`).
    Credential,
    /// Credentials a shell may read but not write: `~/.ssh`, so SSH git works.
    ShellReadable,
}

impl Protection {
    /// What a shell or skill script is denied under such a path.
    fn shell_denies(self) -> Option<Access> {
        Some(match self {
            Protection::DaemonOwned | Protection::Credential => Access::ReadWrite,
            Protection::ShellReadable => Access::Write,
        })
    }

    /// What an external agent process is denied there.
    fn agent_denies(self) -> Option<Access> {
        (self == Protection::DaemonOwned).then_some(Access::ReadWrite)
    }
}

/// A path the sandbox protects, and what it holds.
#[derive(Clone, Debug)]
pub struct ProtectedPath {
    pub path: PathBuf,
    pub protection: Protection,
}

impl ProtectedPath {
    pub fn new(path: impl Into<PathBuf>, protection: Protection) -> Self {
        Self { path: path.into(), protection }
    }
}

/// What every rebinding of one sandbox shares: its protected paths and the exempt
/// directories in them, canonical, and whether confined processes can run.
#[derive(Debug)]
struct Policy {
    protected: Vec<ProtectedPath>,
    exempt: Vec<PathBuf>,
    processes: ProcessPolicy,
}

impl Policy {
    /// Whether the canonical `path` is protected: the deepest entry that holds it
    /// decides, so an exempt directory in a protected one is open and a protected
    /// path in that exempt directory is protected again. An exempt directory that
    /// is itself protected stays protected.
    fn protects(&self, path: &Path) -> bool {
        let depth = |entry: &Path| path.starts_with(entry).then(|| entry.components().count());
        let protected = self.protected.iter().filter_map(|entry| depth(&entry.path)).max();
        let exempt = self.exempt.iter().filter_map(|entry| depth(entry)).max();
        protected.is_some() && protected >= exempt
    }
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sandbox").field("root", &self.root).field("policy", &self.policy).finish()
    }
}

impl Sandbox {
    /// A sandbox that protects nothing and takes the system `sandbox-exec` to work,
    /// for tests and workspace-free agents.
    pub fn new(root: PathBuf, limits: SandboxLimits) -> anyhow::Result<Arc<Self>> {
        Self::protecting(root, limits, &[], &[], ProcessPolicy::default())
    }

    /// A sandbox that also refuses every path under `protected` but in `exempt`,
    /// including paths that do not exist yet, and confines processes as `processes`
    /// allows.
    pub fn protecting(
        root: PathBuf,
        limits: SandboxLimits,
        protected: &[ProtectedPath],
        exempt: &[PathBuf],
        processes: ProcessPolicy,
    ) -> anyhow::Result<Arc<Self>> {
        let protected = protected
            .iter()
            .map(|entry| ProtectedPath::new(canonical_projection(&entry.path), entry.protection))
            .collect();
        let exempt = exempt.iter().map(|path| opening(path)).collect();
        Self::with_policy(root, limits, Arc::new(Policy { protected, exempt, processes }))
    }

    /// The same policy (limits, protected paths, process confinement) over another root.
    pub fn rebind(&self, root: PathBuf, limits: SandboxLimits) -> anyhow::Result<Arc<Self>> {
        Self::with_policy(root, limits, self.policy.clone())
    }

    fn with_policy(root: PathBuf, limits: SandboxLimits, policy: Arc<Policy>) -> anyhow::Result<Arc<Self>> {
        let canonical = root.canonicalize().map_err(|e| {
            anyhow::anyhow!(
                "workspace root {} cannot be canonicalized: {e}",
                root.display()
            )
        })?;
        Ok(Arc::new(Self {
            directory: std::fs::File::open(&canonical)?,
            root: canonical,
            limits,
            policy,
        }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Identify the directory actually held by the file tools, even if its
    /// old path has since been replaced.
    pub(crate) fn directory_identity(&self) -> std::io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let metadata = self.directory.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }

    /// Whether the canonical `path` is protected, as `jail` decides it: an
    /// external agent may not take it as its working directory either.
    pub fn protects(&self, path: &Path) -> bool {
        self.policy.protects(path)
    }

    pub fn open_regular(&self, resolved: &Path) -> anyhow::Result<std::fs::File> {
        crate::rooted_file::open_regular(&self.directory, resolved.strip_prefix(&self.root)?)
    }
    pub fn replace(&self, resolved: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        crate::rooted_file::replace(&self.directory, resolved.strip_prefix(&self.root)?, bytes)
    }

    pub fn pin_target(&self, candidate: &str) -> anyhow::Result<crate::rooted_file::PinnedTarget> {
        let resolved = self.jail(candidate)?;
        rooted_file::PinnedTarget::capture(&self.directory, resolved.strip_prefix(&self.root)?)
    }

    pub fn limits(&self) -> SandboxLimits {
        self.limits
    }

    /// Resolve `candidate` to an absolute path that is guaranteed to live
    /// inside the workspace root. The path itself need not exist (for `write`),
    /// but its parent directory must exist and resolve under root.
    pub fn jail(&self, candidate: &str) -> anyhow::Result<PathBuf> {
        if candidate.is_empty() {
            anyhow::bail!("path is empty");
        }
        let raw = Path::new(candidate);
        let combined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };

        // If the candidate exists, canonicalize it directly; otherwise
        // canonicalize the parent and re-attach the file name.
        let resolved = match combined.canonicalize() {
            Ok(p) => p,
            Err(_) => {
                let parent = combined
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("path has no parent: {candidate}"))?;
                let file = combined
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("path has no file name: {candidate}"))?;
                let parent_canon = parent.canonicalize().map_err(|e| {
                    anyhow::anyhow!("parent of {} does not resolve: {e}", candidate)
                })?;
                parent_canon.join(file)
            }
        };

        if !resolved.starts_with(&self.root) {
            anyhow::bail!(
                "path {} escapes workspace root {}",
                resolved.display(),
                self.root.display()
            );
        }
        if self.policy.protects(&resolved) {
            anyhow::bail!("path {} is in a protected directory", resolved.display());
        }
        Ok(resolved)
    }
}

/// Whether `path` lies inside `jail` (review R3): it must be absolute and
/// name no `.` or `..` component (a relative path would resolve against the
/// daemon's directory); resolved through its symbolic links, it must lie in
/// one of the jail's roots and in no protected directory.
#[cfg(test)]
fn contained(jail: &miumiu_core::permission::Jail<'_>, path: &Path) -> bool {
    canonical(path).is_some_and(|resolved| jail.contains(&resolved))
}

/// Where the absolute `path` resolves: the path itself through its symbolic
/// links if it exists, else its nearest existing ancestor so resolved with
/// the rest joined back on. None for a relative path, one naming `.` or
/// `..`, or one whose nearest existing entry does not resolve (a dangling
/// or looping link).
pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    let dotted = path.as_os_str().as_bytes().split(|byte| *byte == b'/').any(|part| part == b"." || part == b"..");
    if !path.is_absolute() || dotted {
        return None;
    }
    let existing = path.ancestors().find(|entry| entry.symlink_metadata().is_ok())?;
    let rest = path.strip_prefix(existing).ok()?;
    let resolved = existing.canonicalize().ok()?;
    Some(if rest.as_os_str().is_empty() { resolved } else { resolved.join(rest) })
}

impl Sandbox {
    /// Whether confined processes can run here: without a working `sandbox-exec`
    /// every confinement below is refused.
    pub fn confines_processes(&self) -> bool {
        self.policy.processes.confines()
    }

    /// The confinement for a shell command: every protected path denied as its
    /// `Protection` says for a shell, and every exempt directory open, as to the file
    /// tools. An explicitly opened directory is writable even under a protected root.
    /// Other protected paths remain denied.
    /// The shell starts with the daemon's allowlisted environment.
    pub fn shell_confinement(&self, opened: Option<&Path>) -> anyhow::Result<Confinement> {
        let processes = &self.policy.processes;
        let launcher = processes.launcher()?;
        let profile = self.profile(Protection::shell_denies, opened.map(|directory| (directory, Access::ReadWrite)))?;
        Ok(profile.confine(launcher, processes.shell_environment()))
    }

    /// A program starts with an empty environment and the shell's path restrictions.
    /// A skill script may additionally read its own package.
    pub fn program_confinement(&self, opened: Option<(&Path, Access)>) -> anyhow::Result<Confinement> {
        let launcher = self.policy.processes.launcher()?;
        let profile = self.profile(Protection::shell_denies, opened)?;
        Ok(profile.confine(launcher, &[]))
    }

    /// The confinement for an external agent process (an ACP agent such as agy; not
    /// Codex, whose own command sandbox cannot start inside it): only the daemon's
    /// own data is denied, so it reads neither the API keys in `config.json` nor the
    /// capabilities for the daemon's control API, while it reads its own login.
    /// Nothing but the exempt directories is opened, and the environment is empty:
    /// the driver sets what its agent needs.
    pub fn agent_confinement(&self) -> anyhow::Result<Confinement> {
        let launcher = self.policy.processes.launcher()?;
        let profile = self.profile(Protection::agent_denies, None)?;
        Ok(profile.confine(launcher, &[]))
    }

    // In order: deny each protected path, then open each exempt directory and the
    // `opened` one where it lies in a denied path, shallowest first, each re-denying
    // the protected paths inside it, so that, as in `jail`, the deepest entry holding
    // a path decides; last, keep every ancestor of a protected path and every exempt
    // directory in place.
    fn profile(&self, denies: fn(Protection) -> Option<Access>, opened: Option<(&Path, Access)>) -> anyhow::Result<Profile> {
        let denied: Vec<(&Path, Access)> = self
            .policy
            .protected
            .iter()
            .filter_map(|entry| Some((entry.path.as_path(), denies(entry.protection)?)))
            .collect();
        let mut profile = Profile::allowing_default();
        for (path, access) in &denied {
            profile.deny(*access, path)?;
        }
        let opened = opened.map(|(directory, access)| (opening(directory), access));
        let mut openings: Vec<(&Path, Access)> = self.policy.exempt.iter().map(|path| (path.as_path(), Access::ReadWrite)).collect();
        openings.extend(opened.as_ref().map(|(directory, access)| (directory.as_path(), *access)));
        openings.sort_by_key(|(directory, _)| directory.components().count());
        for (directory, access) in openings {
            open(&mut profile, &denied, directory, access)?;
        }
        // Rules match paths, so renaming an ancestor would carry a protected path out
        // from under its rule (`mv ~/.miumiu x`, then read `x/config.json`). No
        // ancestor may be renamed or removed; written last, no opening reopens one.
        // Nor may an exempt directory in a denied path: the tools' workspace would
        // be gone until a restart, and a symlink put in its place exempts nothing.
        let ancestors: BTreeSet<&Path> = denied.iter().flat_map(|(path, _)| path.ancestors().skip(1)).collect();
        let exempt = self.policy.exempt.iter().filter(|path| denied.iter().any(|(denied, _)| path.starts_with(denied)));
        for pinned in ancestors.into_iter().chain(exempt.map(PathBuf::as_path)) {
            profile.deny_removal(pinned)?;
        }
        Ok(profile)
    }
}

/// Opens `directory` (see [`opening`]) when it lies in a denied path. Its ancestors
/// in a denied path get their own metadata only, which `cd`, `realpath`, Git and
/// Cargo need, so their other contents can still be neither listed nor stat'ed. A
/// later rule wins, so each denied path inside the opened directory, or the
/// directory itself, is denied again; otherwise opening a large directory would
/// reopen it.
fn open(profile: &mut Profile, denied: &[(&Path, Access)], directory: &Path, access: Access) -> anyhow::Result<()> {
    if !denied.iter().any(|(path, _)| directory.starts_with(path)) {
        return Ok(());
    }
    profile.allow(access, directory)?;
    let hidden = |ancestor: &Path| denied.iter().any(|(path, access)| access.reads() && ancestor.starts_with(path));
    for ancestor in directory.ancestors().skip(1).filter(|ancestor| hidden(ancestor)) {
        profile.allow_metadata(ancestor)?;
    }
    for (path, access) in denied.iter().filter(|(path, _)| path.starts_with(directory)) {
        profile.deny(*access, path)?;
    }
    Ok(())
}

/// The path a directory opened in a protected one is named by: its parent
/// canonical, its own name as given, whether or not it exists. Resolving the name
/// too would let a symlink put in the directory's place (`workspace -> ..`) open
/// what it points to; a rule on the symlink's own path opens nothing, since the
/// kernel resolves it first, and `jail` never produces a path through it.
fn opening(directory: &Path) -> PathBuf {
    match (directory.parent(), directory.file_name()) {
        (Some(parent), Some(name)) => canonical_projection(parent).join(name),
        _ => canonical_projection(directory),
    }
}

/// Where `path` resolves once created: its nearest existing ancestor canonicalized
/// (symlinks such as macOS `/var` -> `/private/var` followed) with the rest appended,
/// so it compares against the canonical paths `jail` produces.
fn canonical_projection(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            return missing.iter().rev().fold(canonical, |acc, part| acc.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The workspace check of an edit (review R3): a path must be absolute,
    /// name no `.` or `..`, and resolve, through its links, into a root and
    /// out of every protected directory. A path that does not exist yet
    /// resolves through its nearest existing ancestor; a dangling link does
    /// not resolve at all.
    #[test]
    fn a_path_is_inside_the_jail_only_where_it_resolves_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), workspace.join("escape")).unwrap();
        std::os::unix::fs::symlink(workspace.join("src"), root.join("outside/back")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), workspace.join("dangling")).unwrap();
        let roots = [workspace.clone()];
        let protects = |path: &Path| path.ends_with("guarded") || path.starts_with(root.join("ws/guarded"));
        let jail = miumiu_core::permission::Jail { roots: &roots, protects: &protects };
        let at = |path: PathBuf| contained(&jail, &path);

        assert!(at(workspace.join("src/main.rs")), "an existing directory's new file");
        assert!(at(workspace.join("src/new/deeper/file.rs")), "a path that does not exist yet");
        assert!(at(root.join("outside/back/main.rs")), "a link from outside into the workspace");
        assert!(!at(workspace.join("escape/file.rs")), "a link out of the workspace");
        assert!(!at(workspace.join("dangling")), "a dangling link");
        assert!(!at(workspace.join("dangling/file.rs")), "below a dangling link");
        assert!(!at(workspace.join("guarded/file.rs")), "a protected directory in the workspace");
        assert!(!at(workspace.join("src/../../outside/file.rs")), "a `..` component");
        assert!(!at(workspace.join("nope/../../../etc/passwd")), "R3's example");
        assert!(!at(workspace.join("./src/main.rs")), "a `.` component");
        assert!(!at(workspace.join("src/.")), "a trailing `.`");
        assert!(!at(PathBuf::from("src/main.rs")), "a relative path");
        assert!(!at(root.join("outside/file.rs")), "outside the workspace");
        // The temporary directory's own alias (/var for /private/var on
        // macOS) resolves to the same canonical workspace.
        let alias = Path::new("/var").join(workspace.strip_prefix("/private/var").unwrap_or(&workspace));
        if alias != workspace && alias.exists() {
            assert!(at(alias.join("src/main.rs")), "the workspace through an alias");
        }
    }

    #[test]
    fn protected_directories_are_refused_inside_the_workspace_and_carry_over_on_rebind() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join(".miumiu");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.json"), b"{\"apiKey\":\"sk\"}").unwrap();
        let sb = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &[ProtectedPath::new(&data, Protection::DaemonOwned)], &[], ProcessPolicy::default()).unwrap();
        assert!(sb.jail("notes.txt").is_ok());
        assert!(sb.jail(".miumiu/config.json").unwrap_err().to_string().contains("protected"));
        assert!(sb.jail(".miumiu/new.txt").is_err());
        let rebound = sb.rebind(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap();
        assert!(rebound.jail(".miumiu/config.json").is_err());
        // A workspace inside a protected directory exposes nothing of it.
        let inside = sb.rebind(data, SandboxLimits::default()).unwrap();
        assert!(inside.jail("config.json").is_err());
    }

    #[test]
    fn a_protected_directory_created_after_the_sandbox_is_still_refused() {
        // tempdir sits under a symlink on macOS (/var -> /private/var), the case where a
        // missing protected path kept as given would never match the canonical jail path.
        let tmp = tempfile::tempdir().unwrap();
        let later = tmp.path().join("data/plugins");
        let sb = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &[ProtectedPath::new(&later, Protection::Credential)], &[], ProcessPolicy::default()).unwrap();
        std::fs::create_dir_all(&later).unwrap();
        std::fs::write(later.join("token"), b"secret").unwrap();
        assert!(sb.jail("data/plugins/token").unwrap_err().to_string().contains("protected"));
        assert!(sb.jail("data/other.txt").is_ok());
    }

    fn fixture() -> (tempfile::TempDir, Arc<Sandbox>) {
        let tmp = tempfile::tempdir().unwrap();
        let sb = Sandbox::new(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap();
        (tmp, sb)
    }

    #[test]
    fn jail_allows_workspace_and_rejects_empty_traversal_or_symlink_escapes() {
        let (tmp, sb) = fixture();
        assert!(sb.jail("a.txt").unwrap().ends_with("a.txt"));
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        std::fs::write(tmp.path().join("sub/file.txt"), b"hi").unwrap();
        assert!(sb.jail("sub/file.txt").unwrap().ends_with("sub/file.txt"));

        assert!(sb.jail("").is_err());
        let outside_dir = tempfile::tempdir().unwrap();
        std::fs::write(outside_dir.path().join("secret"), b"shh").unwrap();
        std::os::unix::fs::symlink(outside_dir.path().join("secret"), tmp.path().join("link")).unwrap();
        assert!(sb.jail("link").unwrap_err().to_string().contains("escapes"));
        assert!(sb.jail("/etc/passwd").is_err());

        let outside = tmp.path().parent().unwrap().join("outside.txt");
        std::fs::write(&outside, b"hi").unwrap();
        let candidate = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let err = sb.jail(&candidate).unwrap_err();
        let _ = std::fs::remove_file(&outside);
        assert!(err.to_string().contains("escapes"));
    }

    /// Runs `script` with `/bin/sh -c` under `confinement` in `cwd`; true when it
    /// exits 0. Paths in scripts are the tempdir's `/var/...` alias, which the
    /// kernel resolves before it checks the canonical profile.
    async fn sh(confinement: &Confinement, cwd: &Path, script: &str) -> (bool, String) {
        let output = confinement
            .command("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(cwd)
            .output()
            .await
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn sandbox(root: &Path, protected: &[ProtectedPath]) -> Arc<Sandbox> {
        Sandbox::protecting(root.to_path_buf(), SandboxLimits::default(), protected, &[], ProcessPolicy::default()).unwrap()
    }

    /// A home with credentials, beside a data root, both under a tempdir.
    fn owner_home(tmp: &Path) -> (PathBuf, Vec<ProtectedPath>) {
        let home = tmp.join("home");
        write(&home.join(".aws/credentials"), "aws-secret");
        write(&home.join(".netrc"), "netrc-secret");
        write(&home.join(".ssh/id_test"), "ssh-key");
        write(&home.join(".config/gcloud/creds"), "gcloud-secret");
        write(&tmp.join("data/config.json"), "api-key");
        let protected = vec![
            ProtectedPath::new(tmp.join("data"), Protection::DaemonOwned),
            ProtectedPath::new(home.join(".aws"), Protection::Credential),
            ProtectedPath::new(home.join(".config/gcloud"), Protection::Credential),
            ProtectedPath::new(home.join(".netrc"), Protection::Credential),
            ProtectedPath::new(home.join(".ssh"), Protection::ShellReadable),
        ];
        (home, protected)
    }

    #[tokio::test]
    async fn a_shell_in_the_home_reads_none_of_its_credentials_but_the_ssh_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, protected) = owner_home(tmp.path());
        // The home itself is the workspace: it lies in no protected path, so nothing
        // is opened and its credential directories stay denied.
        let shell = sandbox(&home, &protected).shell_confinement(Some(&home)).unwrap();
        assert!(!shell.profile().contains("(allow file-read* file-write*"), "{}", shell.profile());
        let data = tmp.path().join("data/config.json");
        for denied in [
            "cat .aws/credentials".to_string(),
            "cat .netrc".into(),
            format!("cat {}", data.display()),
            "echo stolen > .aws/new".into(),
            "echo stolen >> .ssh/id_test".into(),
            "touch .ssh/new_key".into(),
            // Through a symlink in the workspace and in a grandchild process alike.
            format!("ln -s {} link && cat link", data.display()),
            "ln -s .aws/credentials aws && cat aws".into(),
            "sh -c 'sh -c \"cat .aws/credentials\"'".into(),
            // A hard link names the same file elsewhere; renaming an ancestor of a
            // protected path, the workspace itself included, would move it out of
            // its rule.
            "ln .aws/credentials hard && cat hard".into(),
            "mv .config .cfg && cat .cfg/gcloud/creds".into(),
            "cd .. && mv home moved && cat moved/.aws/credentials".into(),
        ] {
            let (ok, output) = sh(&shell, &home, &denied).await;
            assert!(!ok && output.contains("Operation not permitted"), "{denied}: {output}");
            assert!(!output.contains("secret") && !output.contains("api-key"), "{denied}: {output}");
        }
        assert_eq!(sh(&shell, &home, "cat .ssh/id_test").await, (true, "ssh-key".into()));
        assert_eq!(sh(&shell, &home, "echo notes > notes.txt && cat notes.txt").await, (true, "notes\n".into()));
        assert_eq!(std::fs::read_to_string(home.join(".ssh/id_test")).unwrap(), "ssh-key");
        // Inside an ancestor everything else is still possible.
        let (ok, output) = sh(&shell, &home, "mkdir .config/tool && echo x > .config/tool/a && mv .config/tool/a .config/tool/b && rm -r .config/tool").await;
        assert!(ok, "{output}");
    }

    #[tokio::test]
    async fn a_worktree_opened_in_the_data_root_works_while_the_rest_of_it_stays_denied() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, protected) = owner_home(tmp.path());
        write(&tmp.path().join("data/checkouts/other/secret.txt"), "other-secret");
        let repo = tmp.path().join("repo");
        write(&repo.join("README"), "readme");
        let git = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).current_dir(dir).status().unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "README"]);
        git(&repo, &["commit", "-qm", "base"]);
        let worktree = tmp.path().join("data/checkouts/w1");
        git(&repo, &["worktree", "add", "-q", "--detach", worktree.to_str().unwrap()]);

        let shell = sandbox(&home, &protected).shell_confinement(Some(&worktree)).unwrap();
        let (ok, output) = sh(&shell, &worktree, "cd . && realpath . && git status --porcelain && echo change > new.txt && cat new.txt && git add new.txt && git status --porcelain").await;
        assert!(ok, "{output}");
        assert!(output.contains("change\nA  new.txt"), "{output}");
        let credentials = format!("cat {}", home.join(".aws/credentials").display());
        for denied in ["cat ../../config.json", "ls ..", "ls ../..", "cat ../other/secret.txt", "stat ../other", &credentials] {
            let (ok, output) = sh(&shell, &worktree, denied).await;
            assert!(!ok && output.contains("Operation not permitted"), "{denied}: {output}");
        }
    }

    #[tokio::test]
    async fn an_exempt_directory_in_a_protected_one_is_open_but_what_is_protected_in_it_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let workspace = data.join("workspace");
        write(&data.join("config.json"), "api-key");
        write(&workspace.join("notes.txt"), "notes");
        write(&workspace.join(".secrets/token"), "token-secret");
        let protected = [
            ProtectedPath::new(&data, Protection::DaemonOwned),
            ProtectedPath::new(workspace.join(".secrets"), Protection::Credential),
        ];
        let sb = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &protected, &[workspace.clone()], ProcessPolicy::default()).unwrap();
        assert!(sb.jail("data/workspace/notes.txt").is_ok());
        for refused in ["data/config.json", "data/other", "data/workspace/.secrets/token"] {
            assert!(sb.jail(refused).unwrap_err().to_string().contains("protected"), "{refused}");
        }
        let shell = sb.shell_confinement(None).unwrap();
        assert_eq!(sh(&shell, &workspace, "cd . && cat notes.txt && echo more >> notes.txt").await, (true, "notes".into()));
        for denied in ["cat ../config.json", "ls ..", "cat .secrets/token"] {
            let (ok, output) = sh(&shell, &workspace, denied).await;
            assert!(!ok && output.contains("Operation not permitted"), "{denied}: {output}");
        }
        // An exempt directory that is itself protected stays protected.
        let same = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &protected, &[data.clone()], ProcessPolicy::default()).unwrap();
        assert!(same.jail("data/config.json").unwrap_err().to_string().contains("protected"));
        let (ok, output) = sh(&same.shell_confinement(None).unwrap(), tmp.path(), "cat data/config.json").await;
        assert!(!ok && output.contains("Operation not permitted"), "{output}");
    }

    #[tokio::test]
    async fn a_protected_path_inside_an_opened_directory_is_denied_again() {
        // The opening comes after the denials, and a later rule wins: without the
        // second denial the opened worktree would expose the credential inside it.
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("data/checkouts/w1");
        write(&worktree.join("src/main.rs"), "fn main() {}");
        write(&worktree.join(".secrets/token"), "token-secret");
        write(&worktree.join(".ssh/id_test"), "ssh-key");
        let protected = [
            ProtectedPath::new(tmp.path().join("data"), Protection::DaemonOwned),
            ProtectedPath::new(worktree.join(".secrets"), Protection::Credential),
            ProtectedPath::new(worktree.join(".ssh"), Protection::ShellReadable),
        ];
        let shell = sandbox(tmp.path(), &protected).shell_confinement(Some(&worktree)).unwrap();
        assert_eq!(sh(&shell, &worktree, "cat src/main.rs").await, (true, "fn main() {}".into()));
        assert_eq!(sh(&shell, &worktree, "cat .ssh/id_test").await, (true, "ssh-key".into()));
        for denied in ["cat .secrets/token", "echo x >> .ssh/id_test"] {
            let (ok, output) = sh(&shell, &worktree, denied).await;
            assert!(!ok && output.contains("Operation not permitted"), "{denied}: {output}");
        }
    }

    #[tokio::test]
    async fn a_script_runs_from_its_protected_package_and_writes_nothing_there() {
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        let package = skills.join("demo");
        write(&package.join("SKILL.md"), "demo skill");
        write(&skills.join("other/SKILL.md"), "other skill");
        let script = package.join("scripts/run.sh");
        write(&script, "#!/bin/sh\ncat SKILL.md\n");
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let protected = [ProtectedPath::new(&skills, Protection::DaemonOwned)];
        let confinement = sandbox(tmp.path(), &protected).program_confinement(Some((&package, Access::Read))).unwrap();
        let output = confinement.command(&script).current_dir(&package).output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"demo skill");
        for denied in ["touch written", "echo x >> SKILL.md", "cat ../other/SKILL.md"] {
            let (ok, output) = sh(&confinement, &package, denied).await;
            assert!(!ok && output.contains("Operation not permitted"), "{denied}: {output}");
        }
    }

    #[tokio::test]
    async fn an_external_agent_is_kept_only_out_of_the_daemons_data() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, mut protected) = owner_home(tmp.path());
        write(&home.join(".codex/auth.json"), "codex-login");
        write(&home.join(".miumiu/config.json"), "api-key");
        protected.push(ProtectedPath::new(home.join(".codex"), Protection::Credential));
        protected.push(ProtectedPath::new(home.join(".miumiu/config.json"), Protection::DaemonOwned));
        let agent = sandbox(&home, &protected).agent_confinement().unwrap();
        assert!(!agent.profile().contains("(allow file"), "{}", agent.profile());
        let data = tmp.path().join("data/config.json");
        for denied in [format!("cat {}", data.display()), "cat .miumiu/config.json".into(), "mv .miumiu .mm && cat .mm/config.json".into()] {
            let (ok, output) = sh(&agent, &home, &denied).await;
            assert!(!ok && output.contains("Operation not permitted") && !output.contains("api-key"), "{denied}: {output}");
        }
        assert_eq!(sh(&agent, &home, "cat .codex/auth.json && cat .aws/credentials").await, (true, "codex-loginaws-secret".into()));
    }

    #[tokio::test]
    async fn nothing_is_confined_without_a_working_launcher_or_with_an_unwritable_path() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = ProcessPolicy::probe(PathBuf::from("/nonexistent/sandbox-exec"), Vec::new()).await;
        let unconfined = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &[], &[], missing).unwrap();
        assert!(!unconfined.confines_processes());
        let rebound = unconfined.rebind(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap();
        for refused in [rebound.shell_confinement(None), rebound.program_confinement(Some((tmp.path(), Access::Read))), rebound.agent_confinement()] {
            assert_eq!(refused.unwrap_err().to_string(), "process confinement unavailable");
        }

        let quoted = tmp.path().join("we\"ird");
        std::fs::create_dir(&quoted).unwrap();
        let protecting = sandbox(tmp.path(), &[ProtectedPath::new(&quoted, Protection::Credential)]);
        assert!(protecting.confines_processes());
        let error = protecting.shell_confinement(None).unwrap_err();
        assert!(error.to_string().contains("cannot go into a sandbox profile"), "{error}");
        let opened = sandbox(tmp.path(), &[ProtectedPath::new(tmp.path(), Protection::DaemonOwned)]).shell_confinement(Some(&quoted)).unwrap_err();
        assert!(opened.to_string().contains("cannot go into a sandbox profile"), "{opened}");
    }
}
