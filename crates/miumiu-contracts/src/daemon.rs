//! Shared daemon HTTP wire constants, local capability reading, and setup types.

use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};

pub const DAEMON_API_VERSION: u32 = 2;
pub const DAEMON_API_VERSION_HEADER: &str = "x-miumiu-api-version";
pub const DAEMON_REQUEST_ID_HEADER: &str = "x-miumiu-request-id";
pub const DAEMON_HEALTH_NONCE_HEADER: &str = "x-miumiu-health-nonce";
pub const DAEMON_IDENTITY_PROOF_HEADER: &str = "x-miumiu-identity-proof";
pub const MEMORY_OPERATOR_CAPABILITY_HEADER: &str = "x-miumiu-memory-capability";
pub const DAEMON_MAX_HEALTH_BODY_BYTES: usize = 64 * 1024;
/// Graceful stop budget accommodating the daemon's 10s HTTP server drain,
/// event-bus teardown, and 10s runtime shutdown with headroom.
pub const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(25);

const MAX_CAPABILITY_BYTES: u64 = 256;

/// Validates a caller-supplied nonce sent on `GET /health` to verify daemon identity.
pub fn is_valid_health_nonce(nonce: &str) -> bool {
    (16..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Computes a keyed BLAKE3 proof binding the daemon's private capability,
/// API version, data root, and the caller's fresh nonce.
pub fn daemon_identity_proof(
    capability: &str,
    api_version: u32,
    data_root: &str,
    nonce: &str,
) -> String {
    let key = blake3::derive_key("miumiu daemon identity proof v1", capability.as_bytes());
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(&api_version.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(data_root.as_bytes());
    hasher.update(b"\0");
    hasher.update(nonce.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Verifies a daemon identity proof returned from `GET /health` against the
/// local `0600` capability, expected API version, and data root.
pub fn verify_daemon_identity_proof(
    capability: &str,
    api_version: u32,
    data_root: &str,
    nonce: &str,
    presented: &str,
) -> bool {
    if !is_valid_health_nonce(nonce) || presented.len() != 64 {
        return false;
    }
    let expected = daemon_identity_proof(capability, api_version, data_root, nonce);
    blake3::hash(expected.as_bytes()) == blake3::hash(presented.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupProviderOption {
    pub id: String,
    pub label: String,
    pub uses_subscription: bool,
    pub default_base_url: String,
    pub default_model: String,
}

/// Reads and validates the per-install local capability token from `path`.
pub fn read_capability(path: &Path) -> anyhow::Result<String> {
    let mut open_options = OpenOptions::new();
    open_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = open_options.open(path).with_context(|| {
        format!(
            "cannot open memory operator capability `{}`",
            path.display()
        )
    })?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file(),
        "memory operator capability is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            metadata.permissions().mode() & 0o777 == 0o600,
            "memory operator capability must have mode 0600"
        );
    }
    anyhow::ensure!(
        metadata.len() > 0 && metadata.len() <= MAX_CAPABILITY_BYTES,
        "memory operator capability has an invalid length"
    );
    let mut value = String::new();
    file.take(MAX_CAPABILITY_BYTES + 1)
        .read_to_string(&mut value)?;
    let value = value.trim();
    anyhow::ensure!(
        (32..=128).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
        "memory operator capability has an invalid format"
    );
    Ok(value.to_string())
}

static UNREAPED_DAEMON_CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Reaps any fallback child handles that could not be handed off to a background reaper thread.
pub fn reap_spawned_children() {
    let mut guard = UNREAPED_DAEMON_CHILDREN
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
}

/// RAII handle for a detached daemon child process.
///
/// Dropping a child that is still running spawns a lightweight background reaper thread
/// (with a fallback list drained by [`reap_spawned_children`]) so an exited daemon does not
/// linger as a zombie and keep `kill(pid, 0)` returning alive during restarts.
pub struct SpawnedDaemonChild(Option<Child>);

impl SpawnedDaemonChild {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub fn id(&self) -> Option<u32> {
        self.0.as_ref().map(Child::id)
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let Some(child) = self.0.as_mut() else {
            return Ok(None);
        };
        let status = child.try_wait()?;
        if status.is_some() {
            self.0 = None;
        }
        Ok(status)
    }

    /// Gracefully terminates the child process (`SIGTERM` on Unix) and waits up
    /// to `timeout` before escalating to `kill`, reaping the exit status so no
    /// zombie remains.
    pub fn terminate_and_reap(&mut self, timeout: Duration) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        {
            if let Ok(raw_pid) = i32::try_from(child.id()) {
                unsafe {
                    libc::kill(raw_pid, libc::SIGTERM);
                }
                let deadline = Instant::now() + timeout;
                while Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => return,
                        Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                    }
                }
                if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                    return;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = timeout;
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for SpawnedDaemonChild {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = child.id();
        let slot = Arc::new(Mutex::new(Some(child)));
        let thread_slot = Arc::clone(&slot);
        if std::thread::Builder::new()
            .name(format!("miumiu-reap-{pid}"))
            .spawn(move || {
                if let Some(mut child) = thread_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = child.wait();
                }
            })
            .is_err()
        {
            if let Some(child) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                UNREAPED_DAEMON_CHILDREN
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(child);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalProcessInfo {
    pub pid: u32,
    pub uid: u32,
    pub exec_path: Option<String>,
    pub args: Vec<String>,
    pub daemon_data_root: Option<String>,
}

pub fn read_pid_file(pid_file: &Path) -> Option<u32> {
    std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

pub fn try_remove_pid_file_if_matches(pid_file: &Path, pid: u32) {
    if let Ok(contents) = std::fs::read_to_string(pid_file) {
        if contents.trim().parse::<u32>().ok() == Some(pid) {
            let _ = std::fs::remove_file(pid_file);
        }
    }
}

pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return false;
        }
        let Ok(raw_pid) = i32::try_from(pid) else {
            return false;
        };
        let result = unsafe { libc::kill(raw_pid, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Sends `SIGTERM` to `pid` (if alive), polls up to `timeout` while reaping any
/// locally spawned daemon children, and cleans up `pid_file` if it still names `pid`.
pub fn stop_daemon_pid(pid_file: &Path, pid: u32, timeout: Duration) -> anyhow::Result<()> {
    reap_spawned_children();
    if !is_pid_alive(pid) {
        try_remove_pid_file_if_matches(pid_file, pid);
        return Ok(());
    }
    #[cfg(unix)]
    {
        let Ok(raw_pid) = i32::try_from(pid) else {
            anyhow::bail!("invalid daemon pid {pid}");
        };
        if unsafe { libc::kill(raw_pid, libc::SIGTERM) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(err).context("failed to signal running miumiu daemon");
            }
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            reap_spawned_children();
            if !is_pid_alive(pid) {
                try_remove_pid_file_if_matches(pid_file, pid);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        reap_spawned_children();
        if !is_pid_alive(pid) {
            try_remove_pid_file_if_matches(pid_file, pid);
            return Ok(());
        }
        anyhow::bail!("timed out waiting for miumiu daemon (pid {pid}) to exit");
    }
    #[cfg(not(unix))]
    {
        let _ = timeout;
        anyhow::bail!("daemon stop requires Unix signal support");
    }
}

/// Checks whether a `/health` JSON payload matches an older MiuMiu daemon
/// running under `expected_pid` before identity proofs existed.
pub fn health_payload_matches_legacy_daemon(
    health_json: &serde_json::Value,
    expected_pid: u32,
) -> bool {
    matches!(
        health_json.get("status").and_then(serde_json::Value::as_str),
        Some("ok" | "setup")
    ) && health_json
        .get("version")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|version| !version.trim().is_empty())
        && health_json.get("pid").and_then(serde_json::Value::as_u64)
            == Some(u64::from(expected_pid))
}

fn normalize_data_root(root: &str) -> &str {
    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() && !root.is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn data_roots_match(left: &str, right: &str) -> bool {
    if normalize_data_root(left) == normalize_data_root(right) {
        return true;
    }
    matches!(
        (std::fs::canonicalize(left), std::fs::canonicalize(right)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// Verifies via local OS process metadata that `proc_info` is an owned
/// `miumiu` / `miumiu-desktop service start --foreground` daemon for `expected_data_root`.
pub fn is_owned_miumiu_daemon_process(
    proc_info: &LocalProcessInfo,
    expected_pid: u32,
    current_pid: u32,
    current_uid: u32,
    expected_data_root: &str,
    default_data_root: Option<&str>,
) -> bool {
    if expected_pid <= 1 || expected_pid == current_pid || proc_info.pid != expected_pid {
        return false;
    }
    if proc_info.uid != current_uid {
        return false;
    }
    let exe_source = proc_info
        .exec_path
        .as_deref()
        .map(|path| path.strip_suffix(" (deleted)").unwrap_or(path))
        .or_else(|| proc_info.args.first().map(String::as_str));
    let Some(exe_name) = exe_source
        .and_then(|path| Path::new(path).file_name())
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    if !matches!(exe_name, "miumiu" | "miumiu-desktop") {
        return false;
    }
    if proc_info.args.len() != 4 || proc_info.args[1..] != ["service", "start", "--foreground"] {
        return false;
    }
    match proc_info
        .daemon_data_root
        .as_deref()
        .filter(|root| !root.trim().is_empty())
    {
        Some(proc_root) => data_roots_match(proc_root, expected_data_root),
        None => default_data_root
            .is_some_and(|default_root| data_roots_match(default_root, expected_data_root)),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn apply_daemon_data_root_env_entry(slice: &[u8], daemon_data_root: &mut Option<String>) {
    if let Ok(entry) = std::str::from_utf8(slice) {
        if let Some(value) = entry.strip_prefix("MIUMIU_DAEMON_DATA_ROOT=") {
            *daemon_data_root = (!value.trim().is_empty()).then(|| value.to_string());
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_procargs2(bytes: &[u8]) -> Option<(String, Vec<String>, Option<String>)> {
    const MAX_PROCARGS_COUNT: i32 = 4096;
    if bytes.len() < std::mem::size_of::<i32>() {
        return None;
    }
    let argc = i32::from_ne_bytes(bytes[..4].try_into().ok()?);
    if argc <= 0 || argc > MAX_PROCARGS_COUNT {
        return None;
    }
    let mut pos = 4usize;
    let exec_end = bytes[pos..].iter().position(|&byte| byte == 0)?;
    let exec_path = String::from_utf8_lossy(&bytes[pos..pos + exec_end]).into_owned();
    if exec_path.is_empty() {
        return None;
    }
    pos += exec_end;
    while pos < bytes.len() && bytes[pos] == 0 {
        pos += 1;
    }
    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        if pos >= bytes.len() {
            return None;
        }
        let rel_end = bytes[pos..].iter().position(|&byte| byte == 0)?;
        args.push(String::from_utf8_lossy(&bytes[pos..pos + rel_end]).into_owned());
        pos += rel_end + 1;
    }
    let mut daemon_data_root = None;
    while pos < bytes.len() && bytes[pos] != 0 {
        let rel_end = bytes[pos..]
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(bytes.len() - pos);
        apply_daemon_data_root_env_entry(&bytes[pos..pos + rel_end], &mut daemon_data_root);
        pos += rel_end + 1;
    }
    Some((exec_path, args, daemon_data_root))
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_fields(
    pid: u32,
    status: &str,
    exe: Option<String>,
    cmdline: &[u8],
    environ: &[u8],
) -> Option<LocalProcessInfo> {
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|val| val.parse::<u32>().ok())?;
    let exec_path = exe.map(|path| path.strip_suffix(" (deleted)").unwrap_or(&path).to_string());
    let mut args: Vec<String> = cmdline
        .split(|&byte| byte == 0)
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();
    while args.last().is_some_and(String::is_empty) {
        args.pop();
    }
    if args.is_empty() {
        return None;
    }
    let mut daemon_data_root = None;
    for slice in environ.split(|&byte| byte == 0) {
        if !slice.is_empty() {
            apply_daemon_data_root_env_entry(slice, &mut daemon_data_root);
        }
    }
    Some(LocalProcessInfo {
        pid,
        uid,
        exec_path,
        args,
        daemon_data_root,
    })
}

#[cfg(target_os = "macos")]
pub fn inspect_local_process(pid: u32) -> Option<LocalProcessInfo> {
    const MAX_PROCARGS2_BYTES: usize = 1024 * 1024;
    let raw_pid = libc::c_int::try_from(pid).ok()?;
    if raw_pid <= 0 {
        return None;
    }

    let mut bsd_info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let bsd_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    let written = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd_info.as_mut_ptr().cast(),
            bsd_size,
        )
    };
    if written != bsd_size {
        return None;
    }
    let bsd_info = unsafe { bsd_info.assume_init() };
    let uid = bsd_info.pbi_uid;

    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, raw_pid];
    let mut size: libc::size_t = 0;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size == 0
    {
        return None;
    }
    let alloc_size = size.saturating_add(1024).min(MAX_PROCARGS2_BYTES);
    let mut buf = vec![0u8; alloc_size];
    let mut actual_size: libc::size_t = alloc_size;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut actual_size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buf.truncate(actual_size.min(buf.len()));
    let (exec_path, args, daemon_data_root) = parse_macos_procargs2(&buf)?;
    Some(LocalProcessInfo {
        pid: bsd_info.pbi_pid,
        uid,
        exec_path: Some(exec_path),
        args,
        daemon_data_root,
    })
}

#[cfg(target_os = "linux")]
pub fn inspect_local_process(pid: u32) -> Option<LocalProcessInfo> {
    if pid == 0 {
        return None;
    }
    let proc_dir = Path::new("/proc").join(pid.to_string());
    let status = std::fs::read_to_string(proc_dir.join("status")).ok()?;
    let exe = std::fs::read_link(proc_dir.join("exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let cmdline = std::fs::read(proc_dir.join("cmdline")).ok()?;
    let environ = std::fs::read(proc_dir.join("environ")).ok()?;
    parse_linux_proc_fields(pid, &status, exe, &cmdline, &environ)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn inspect_local_process(_pid: u32) -> Option<LocalProcessInfo> {
    None
}

fn current_effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Identifies an unverified listener on the local daemon port as an outdated
/// MiuMiu daemon owned by the current user for `data_root` so it can be replaced
/// safely instead of leaking credentials or wedging startup.
pub fn identify_owned_unverified_daemon(
    pid_file: &Path,
    data_root: &str,
    default_data_root: Option<&str>,
    health_json: &serde_json::Value,
) -> Option<u32> {
    identify_owned_unverified_daemon_with(
        pid_file,
        data_root,
        default_data_root,
        health_json,
        inspect_local_process,
    )
}

pub fn identify_owned_unverified_daemon_with<F>(
    pid_file: &Path,
    data_root: &str,
    default_data_root: Option<&str>,
    health_json: &serde_json::Value,
    inspect: F,
) -> Option<u32>
where
    F: FnOnce(u32) -> Option<LocalProcessInfo>,
{
    let pid = read_pid_file(pid_file)?;
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    if !health_payload_matches_legacy_daemon(health_json, pid) {
        return None;
    }
    let current_uid = current_effective_uid()?;
    let proc_info = inspect(pid)?;
    is_owned_miumiu_daemon_process(
        &proc_info,
        pid,
        std::process::id(),
        current_uid,
        data_root,
        default_data_root,
    )
    .then_some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_identity_proof_binds_capability_version_root_and_nonce() {
        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let root = "/tmp/miumiu-root";
        let nonce = "nonce_0123456789abcdef";
        let proof = daemon_identity_proof(cap, DAEMON_API_VERSION, root, nonce);
        assert_eq!(proof.len(), 64);
        assert!(verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            "wrong-cap-0123456789abcdef0123456789abcdef",
            DAEMON_API_VERSION,
            root,
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION + 1,
            root,
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            "/tmp/other-root",
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            "other_nonce_0123456789",
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            "short",
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            "bad nonce with spaces!!",
            &proof
        ));
    }

    #[test]
    fn parse_macos_procargs2_extracts_exec_args_and_data_root() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&4i32.to_ne_bytes());
        buf.extend_from_slice(b"/tmp/build/miumiu-desktop\0\0\0\0");
        buf.extend_from_slice(b"/tmp/build/miumiu-desktop\0service\0start\0--foreground\0");
        buf.extend_from_slice(b"PATH=/usr/bin\0MIUMIU_DAEMON_DATA_ROOT=/Users/test/.miumiu\0HOME=/Users/test\0\0");

        let (exec_path, args, root) = parse_macos_procargs2(&buf).unwrap();
        assert_eq!(exec_path, "/tmp/build/miumiu-desktop");
        assert_eq!(
            args,
            vec![
                "/tmp/build/miumiu-desktop",
                "service",
                "start",
                "--foreground"
            ]
        );
        assert_eq!(root.as_deref(), Some("/Users/test/.miumiu"));

        let mut no_env_buf = Vec::new();
        no_env_buf.extend_from_slice(&4i32.to_ne_bytes());
        no_env_buf.extend_from_slice(b"/tmp/build/miumiu\0");
        no_env_buf.extend_from_slice(b"miumiu\0service\0start\0--foreground\0");
        let (exec_path2, args2, root2) = parse_macos_procargs2(&no_env_buf).unwrap();
        assert_eq!(exec_path2, "/tmp/build/miumiu");
        assert_eq!(args2, vec!["miumiu", "service", "start", "--foreground"]);
        assert_eq!(root2, None);

        assert!(parse_macos_procargs2(&[]).is_none());
        assert!(parse_macos_procargs2(&0i32.to_ne_bytes()).is_none());
        assert!(parse_macos_procargs2(&9999i32.to_ne_bytes()).is_none());
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&4i32.to_ne_bytes());
        truncated.extend_from_slice(b"/tmp/miumiu\0/tmp/miumiu\0service\0");
        assert!(parse_macos_procargs2(&truncated).is_none());
    }

    #[test]
    fn parse_linux_proc_fields_extracts_uid_deleted_exe_args_and_env() {
        let status = "Name:\tmiumiu\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\n";
        let cmdline = b"/usr/local/bin/miumiu\0service\0start\0--foreground\0";
        let environ = b"HOME=/home/u\0MIUMIU_DAEMON_DATA_ROOT=/home/u/.miumiu\0";
        let info = parse_linux_proc_fields(
            4242,
            status,
            Some("/usr/local/bin/miumiu (deleted)".to_string()),
            cmdline,
            environ,
        )
        .unwrap();
        assert_eq!(info.pid, 4242);
        assert_eq!(info.uid, 1000);
        assert_eq!(info.exec_path.as_deref(), Some("/usr/local/bin/miumiu"));
        assert_eq!(
            info.args,
            vec!["/usr/local/bin/miumiu", "service", "start", "--foreground"]
        );
        assert_eq!(info.daemon_data_root.as_deref(), Some("/home/u/.miumiu"));
    }

    #[test]
    fn owned_miumiu_daemon_process_enforces_identity_uid_exe_args_and_root() {
        let base = LocalProcessInfo {
            pid: 48133,
            uid: 501,
            exec_path: Some("/tmp/miumiu-desktop".to_string()),
            args: vec![
                "/tmp/miumiu-desktop".into(),
                "service".into(),
                "start".into(),
                "--foreground".into(),
            ],
            daemon_data_root: Some("/Users/test/.miumiu".to_string()),
        };

        assert!(is_owned_miumiu_daemon_process(
            &base,
            48133,
            99999,
            501,
            "/Users/test/.miumiu/",
            None,
        ));

        let mut miumiu_cli = base.clone();
        miumiu_cli.exec_path = Some("/usr/local/bin/miumiu".to_string());
        miumiu_cli.daemon_data_root = None;
        assert!(is_owned_miumiu_daemon_process(
            &miumiu_cli,
            48133,
            99999,
            501,
            "/Users/test/.miumiu",
            Some("/Users/test/.miumiu"),
        ));

        // Self PID rejected
        assert!(!is_owned_miumiu_daemon_process(
            &base,
            48133,
            48133,
            501,
            "/Users/test/.miumiu",
            None,
        ));
        // PID <= 1 rejected
        let mut init_proc = base.clone();
        init_proc.pid = 1;
        assert!(!is_owned_miumiu_daemon_process(
            &init_proc,
            1,
            99999,
            501,
            "/Users/test/.miumiu",
            None,
        ));
        // Wrong UID rejected
        assert!(!is_owned_miumiu_daemon_process(
            &base,
            48133,
            99999,
            502,
            "/Users/test/.miumiu",
            None,
        ));
        // Spoofed argv[0] with non-miumiu kernel exec_path rejected
        let mut spoofed = base.clone();
        spoofed.exec_path = Some("/usr/bin/python3".to_string());
        spoofed.args[0] = "miumiu-desktop".to_string();
        assert!(!is_owned_miumiu_daemon_process(
            &spoofed,
            48133,
            99999,
            501,
            "/Users/test/.miumiu",
            None,
        ));
        // Wrong args rejected
        let mut wrong_args = base.clone();
        wrong_args.args = vec!["/tmp/miumiu-desktop".into(), "desktop".into()];
        assert!(!is_owned_miumiu_daemon_process(
            &wrong_args,
            48133,
            99999,
            501,
            "/Users/test/.miumiu",
            None,
        ));
        // Wrong data root rejected
        assert!(!is_owned_miumiu_daemon_process(
            &base,
            48133,
            99999,
            501,
            "/Users/test/.other-miumiu",
            None,
        ));
        assert!(!is_owned_miumiu_daemon_process(
            &miumiu_cli,
            48133,
            99999,
            501,
            "/Users/test/.other-miumiu",
            Some("/Users/test/.miumiu"),
        ));
    }

    #[test]
    fn health_payload_matches_legacy_daemon_validates_fields() {
        assert!(health_payload_matches_legacy_daemon(
            &serde_json::json!({ "status": "setup", "version": "0.1.0", "pid": 48133 }),
            48133
        ));
        assert!(health_payload_matches_legacy_daemon(
            &serde_json::json!({ "status": "ok", "version": "0.1.0", "pid": 48133 }),
            48133
        ));
        assert!(!health_payload_matches_legacy_daemon(
            &serde_json::json!({ "status": "setup" }),
            48133
        ));
        assert!(!health_payload_matches_legacy_daemon(
            &serde_json::json!({ "status": "setup", "version": "", "pid": 48133 }),
            48133
        ));
        assert!(!health_payload_matches_legacy_daemon(
            &serde_json::json!({ "status": "setup", "version": "0.1.0", "pid": 999 }),
            48133
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn inspect_local_process_reads_current_process() {
        let pid = std::process::id();
        let info = inspect_local_process(pid).expect("current process should be inspectable");
        assert_eq!(info.pid, pid);
        assert_eq!(info.uid, unsafe { libc::geteuid() });
        assert!(info.exec_path.is_some());
        assert!(!info.args.is_empty());
    }
}
