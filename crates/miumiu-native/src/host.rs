use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use miumiu_contracts::daemon::{
    is_pid_alive, read_capability, read_pid_file, reap_spawned_children, stop_daemon_pid,
    try_remove_pid_file_if_matches, verify_daemon_identity_proof, SetupProviderOption,
    SpawnedDaemonChild, DAEMON_API_VERSION, DAEMON_HEALTH_NONCE_HEADER,
    DAEMON_IDENTITY_PROOF_HEADER, DAEMON_MAX_HEALTH_BODY_BYTES, DAEMON_STOP_TIMEOUT,
};
use plugin_config::{load_daemon_config, RuntimePaths};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::daemon::{build_http_client, decode_json_response, DaemonHttpClient};
use crate::{DaemonConnection, DaemonHost, LaunchState};

const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const CONTROL_HTTP_TIMEOUT: Duration = Duration::from_secs(2);
const DAEMON_LOG_TAIL_BYTES: usize = 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlStatusPayload {
    api_version: u32,
    data_root: String,
    #[serde(default)]
    needs_setup: Option<bool>,
    #[serde(default)]
    appearance: Option<String>,
    #[serde(default)]
    setup_providers: Vec<SetupProviderOption>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupResponsePayload {
    saved: bool,
    #[serde(default)]
    restart_required: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BootstrapIdentity {
    api_version: u32,
    data_root: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupInput {
    provider: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    add_cua_mcp: bool,
    #[serde(default)]
    cua_path: Option<String>,
}

/// Default [`DaemonHost`] implementation for standalone NSH runs (`nsh run`,
/// `nsh dev`, `nsh package`, and `miumiu-desktop`).
pub struct LocalDaemonHost {
    paths: RuntimePaths,
}

impl LocalDaemonHost {
    /// Constructs a host using `MIUMIU_DESKTOP_DATA_ROOT`, then
    /// `MIUMIU_DAEMON_DATA_ROOT`, or [`RuntimePaths::default_root`].
    pub fn from_env() -> Self {
        let root = std::env::var("MIUMIU_DESKTOP_DATA_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("MIUMIU_DAEMON_DATA_ROOT")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(RuntimePaths::default_root);
        Self {
            paths: RuntimePaths::resolve(&root),
        }
    }

    /// Constructs a host bound to explicit [`RuntimePaths`].
    pub fn with_paths(paths: RuntimePaths) -> Self {
        Self { paths }
    }

    fn ensure_control_connection(
        &self,
    ) -> anyhow::Result<(DaemonConnection, String, ControlStatusPayload)> {
        self.ensure_control_connection_with(|| {
            let exe = resolve_daemon_binary()?;
            let child = spawn_daemon_process(&exe, &self.paths)?;
            Ok((exe, child))
        })
    }

    fn ensure_control_connection_with<S>(
        &self,
        spawn_daemon: S,
    ) -> anyhow::Result<(DaemonConnection, String, ControlStatusPayload)>
    where
        S: FnOnce() -> anyhow::Result<(PathBuf, std::process::Child)>,
    {
        self.paths.bootstrap_directories()?;
        let config = load_daemon_config(&self.paths).map_err(|e| anyhow::anyhow!("{e}"))?;
        let auth_token = config.auth_token.or_else(|| {
            std::env::var("MIUMIU_DAEMON_TOKEN")
                .ok()
                .filter(|t| !t.is_empty())
        });
        let http = build_http_client(Some(CONTROL_HTTP_TIMEOUT))?;

        run_sync_future(async {
            if let Some(found) =
                wait_for_existing_daemon(&http, config.port, auth_token.as_deref(), &self.paths)
                    .await?
            {
                return Ok(found);
            }

            let (exe, spawned_child) = spawn_daemon()?;
            let mut child = SpawnedDaemonChild::new(spawned_child);
            let child_pid = child.id();
            let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
            while Instant::now() < deadline {
                let exited_status = child.try_wait()?;
                match probe_existing_daemon(&http, config.port, auth_token.as_deref(), &self.paths)
                    .await
                {
                    Ok(Some(found)) => return Ok(found),
                    Ok(None) => {
                        if let Some(status) = exited_status {
                            anyhow::bail!(
                                "miumiu daemon exited early ({status}){}",
                                format_log_tail(&self.paths.daemon_log)
                            );
                        }
                    }
                    Err(err) => {
                        if exited_status.is_none() {
                            let _ = tokio::task::spawn_blocking(move || {
                                child.terminate_and_reap(Duration::from_secs(3));
                            })
                            .await;
                        }
                        if let Some(pid) = child_pid {
                            try_remove_pid_file_if_matches(Path::new(&self.paths.pid_file), pid);
                        }
                        return Err(anyhow::anyhow!(
                            "{err} (spawned binary `{}` may be outdated; rebuild `miumiu` or set MIUMIU_BIN)",
                            exe.display()
                        ));
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            anyhow::bail!(
                "miumiu daemon did not become ready on port {} within {}s{}",
                config.port,
                DAEMON_STARTUP_TIMEOUT.as_secs(),
                format_log_tail(&self.paths.daemon_log)
            )
        })
    }

    fn stop_running_daemon(&self) -> anyhow::Result<()> {
        let pid_file = Path::new(&self.paths.pid_file);
        let Some(pid) = read_pid_file(pid_file) else {
            return Ok(());
        };
        stop_daemon_pid(pid_file, pid, DAEMON_STOP_TIMEOUT)
    }

    fn post_setup_action(
        &self,
        conn: &DaemonConnection,
        path: &str,
        request_body: &Value,
    ) -> anyhow::Result<Value> {
        let client = DaemonHttpClient::with_timeout(conn.clone(), Some(CONTROL_HTTP_TIMEOUT))?;
        let resp_val = run_sync_future(client.request_json(
            reqwest::Method::POST,
            path,
            Some(request_body),
        ))?;
        let parsed: SetupResponsePayload = serde_json::from_value(resp_val.clone())
            .with_context(|| format!("invalid {path} response"))?;
        if !parsed.saved {
            return Ok(resp_val);
        }
        if parsed.restart_required {
            self.stop_running_daemon()?;
            let _ = self.ensure_daemon()?;
        } else {
            run_sync_future(wait_for_bootstrap(&client))?;
        }
        Ok(json!({ "saved": true, "restartRequired": false }))
    }
}

impl DaemonHost for LocalDaemonHost {
    fn launch_state(&self) -> anyhow::Result<LaunchState> {
        let (_conn, health_status, status) = self.ensure_control_connection()?;
        let needs_setup = status.needs_setup.is_none_or(|f| f || health_status == "setup");
        let appearance = status
            .appearance
            .filter(|s| matches!(s.as_str(), "system" | "light" | "dark"))
            .unwrap_or_else(|| read_configured_appearance(&self.paths));
        let setup_providers = if status.setup_providers.is_empty() {
            fallback_setup_providers()
        } else {
            status.setup_providers
        };
        Ok(LaunchState {
            needs_setup,
            appearance,
            data_root: self.paths.root.clone(),
            setup_providers,
        })
    }

    fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection> {
        let (conn, health_status, status) = self.ensure_control_connection()?;
        if health_status == "setup" || status.needs_setup == Some(true) {
            anyhow::bail!("daemon requires configuration; complete onboarding first");
        }
        let client = DaemonHttpClient::with_timeout(conn.clone(), Some(CONTROL_HTTP_TIMEOUT))?;
        run_sync_future(wait_for_bootstrap(&client))?;
        Ok(conn)
    }

    fn submit_setup(&self, payload: Value) -> anyhow::Result<Value> {
        let (conn, _, status) = self.ensure_control_connection()?;
        let providers = if status.setup_providers.is_empty() {
            fallback_setup_providers()
        } else {
            status.setup_providers
        };
        let input: SetupInput = serde_json::from_value(payload).context("invalid setup payload")?;
        let provider_id = input.provider.trim();
        anyhow::ensure!(!provider_id.is_empty(), "missing provider");
        let default_model = providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| p.default_model.as_str())
            .unwrap_or("");
        let model = match input.model.trim() {
            "" => default_model,
            m => m,
        };
        anyhow::ensure!(!model.is_empty(), "missing model");
        let cua_path = input
            .cua_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let request_body = json!({
            "provider": provider_id,
            "apiKey": input.api_key.trim(),
            "baseUrl": input.base_url.trim(),
            "model": model,
            "addCuaMcp": input.add_cua_mcp,
            "cuaPath": cua_path,
        });
        self.post_setup_action(&conn, "/v1/setup", &request_body)
    }

    fn skip_setup(&self) -> anyhow::Result<Value> {
        let (conn, _, _) = self.ensure_control_connection()?;
        self.post_setup_action(&conn, "/v1/setup/skip", &json!({}))
    }
}

fn run_sync_future<F: Future>(fut: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(fut),
        Err(_) => crate::tokio_rt().block_on(fut),
    }
}

fn read_configured_appearance(paths: &RuntimePaths) -> String {
    std::fs::read_to_string(&paths.config)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|val| val["desktop"]["appearance"].as_str().map(str::to_owned))
        .filter(|s| matches!(s.as_str(), "system" | "light" | "dark"))
        .unwrap_or_else(|| "system".to_string())
}

fn fallback_setup_providers() -> Vec<SetupProviderOption> {
    [
        ("codex", "Codex (ChatGPT)", true, "", "gpt-5.4"),
        ("custom", "Custom Responses", false, "", "ark/seed-evolving"),
        ("anthropic", "Anthropic", false, "https://api.anthropic.com", "claude-sonnet-4-5"),
        ("openai", "OpenAI", false, "https://api.openai.com/v1", "gpt-4o"),
        ("openrouter", "OpenRouter", false, "https://openrouter.ai/api/v1", "z-ai/glm-4.5-air:free"),
        ("deepseek", "DeepSeek", false, "https://api.deepseek.com", "deepseek-chat"),
        ("zai", "Z.AI", false, "https://api.z.ai/api/paas/v4", "glm-4.7"),
        ("zai-anthropic", "Z.AI Anthropic", false, "https://api.z.ai/api/anthropic", "glm-4.7"),
    ]
    .into_iter()
    .map(|(id, label, sub, url, model)| SetupProviderOption {
        id: id.into(),
        label: label.into(),
        uses_subscription: sub,
        default_base_url: url.into(),
        default_model: model.into(),
    })
    .collect()
}

type ProbeResult = Option<(DaemonConnection, String, ControlStatusPayload)>;

async fn wait_for_existing_daemon(
    http: &reqwest::Client,
    port: u16,
    auth_token: Option<&str>,
    paths: &RuntimePaths,
) -> anyhow::Result<ProbeResult> {
    let mut deadline = None;
    loop {
        if let Some(found) = probe_existing_daemon(http, port, auth_token, paths).await? {
            return Ok(Some(found));
        }
        reap_spawned_children();
        let Some(pid) = read_pid_file(Path::new(&paths.pid_file)).filter(|&p| is_pid_alive(p))
        else {
            return Ok(None);
        };
        let end = *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
        if Instant::now() >= end || !is_pid_alive(pid) {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= max_bytes,
            "daemon response exceeded {max_bytes} byte limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn probe_existing_daemon(
    http: &reqwest::Client,
    port: u16,
    auth_token: Option<&str>,
    paths: &RuntimePaths,
) -> anyhow::Result<ProbeResult> {
    let base_url = format!("http://127.0.0.1:{port}");
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let Ok(health_resp) = http
        .get(format!("{base_url}/health"))
        .header(DAEMON_HEALTH_NONCE_HEADER, &nonce)
        .send()
        .await
    else {
        return Ok(None);
    };
    anyhow::ensure!(
        health_resp.status() == reqwest::StatusCode::OK,
        "refusing to connect to listener on 127.0.0.1:{port}: /health returned HTTP {}",
        health_resp.status().as_u16()
    );
    let proof = health_resp
        .headers()
        .get(DAEMON_IDENTITY_PROOF_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let health_body = read_bounded_bytes(health_resp, DAEMON_MAX_HEALTH_BODY_BYTES)
        .await
        .context("failed to read daemon /health payload")?;
    let capability = read_capability(&paths.memory_operator_capability()).ok();
    let proof_valid = capability.as_deref().is_some_and(|cap| {
        verify_daemon_identity_proof(cap, DAEMON_API_VERSION, &paths.root, &nonce, &proof)
    });
    anyhow::ensure!(
        proof_valid,
        "refusing to connect to unverified listener on 127.0.0.1:{port}: daemon identity proof missing or invalid"
    );
    let health_json: Value =
        serde_json::from_slice(&health_body).context("invalid daemon /health payload")?;
    let health_status = health_json
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "ok" | "setup"))
        .map(str::to_owned)
        .context("unexpected daemon /health status")?;

    let conn = DaemonConnection {
        base_url,
        auth_token: auth_token.map(str::to_owned),
        memory_operator_capability: capability.expect("proof_valid implies capability"),
        data_root: paths.root.clone(),
    };
    let Ok(client) = DaemonHttpClient::with_timeout(conn.clone(), Some(CONTROL_HTTP_TIMEOUT))
    else {
        return Ok(None);
    };
    let Some(status) = client
        .get_json("/v1/setup/status")
        .await
        .ok()
        .and_then(|v| serde_json::from_value::<ControlStatusPayload>(v).ok())
    else {
        return Ok(None);
    };
    anyhow::ensure!(
        status.api_version == DAEMON_API_VERSION,
        "daemon on port {port} speaks API version {} (expected {})",
        status.api_version,
        DAEMON_API_VERSION
    );
    anyhow::ensure!(
        status.data_root == paths.root,
        "daemon on port {port} belongs to data root `{}` (expected `{}`)",
        status.data_root,
        paths.root
    );
    Ok(Some((conn, health_status, status)))
}

async fn wait_for_bootstrap(client: &DaemonHttpClient) -> anyhow::Result<()> {
    let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
    let base_url = client.conn().base_url.as_str();
    loop {
        match client
            .authorize(client.raw().get(format!("{base_url}/v1/bootstrap")))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let boot: BootstrapIdentity =
                    serde_json::from_value(decode_json_response(resp).await?)
                        .context("invalid /v1/bootstrap response")?;
                anyhow::ensure!(boot.api_version == DAEMON_API_VERSION, "daemon API version mismatch");
                anyhow::ensure!(
                    boot.data_root == client.conn().data_root,
                    "daemon owns data root `{}`, expected `{}`",
                    boot.data_root,
                    client.conn().data_root
                );
                return Ok(());
            }
            Ok(resp) => {
                let code = resp.status();
                if let Ok(h) = client.raw().get(format!("{base_url}/health")).send().await {
                    if let Ok(v) = h.json::<Value>().await {
                        anyhow::ensure!(
                            v.get("status").and_then(Value::as_str) != Some("setup"),
                            "daemon requires configuration; complete setup first"
                        );
                    }
                }
                if Instant::now() >= deadline {
                    anyhow::bail!("daemon /v1/bootstrap returned HTTP {}", code.as_u16());
                }
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err).context("daemon runtime did not become ready");
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn spawn_daemon_process(exe: &Path, paths: &RuntimePaths) -> anyhow::Result<std::process::Child> {
    let log_path = Path::new(&paths.daemon_log);
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stdout_log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("cannot open daemon log `{}`", log_path.display()))?;
    let stderr_log = stdout_log.try_clone()?;

    let mut cmd = Command::new(exe);
    cmd.env("MIUMIU_DAEMON_DATA_ROOT", &paths.root)
        .args(["service", "start", "--foreground"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
        .with_context(|| format!("failed to launch daemon `{}`", exe.display()))
}

fn format_log_tail(path: &str) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() || buf.is_empty() {
        return String::new();
    }
    let start = buf.len().saturating_sub(DAEMON_LOG_TAIL_BYTES);
    let tail = String::from_utf8_lossy(&buf[start..]).trim().to_string();
    if tail.is_empty() {
        String::new()
    } else {
        format!(":\n{tail}")
    }
}

pub(crate) fn resolve_daemon_binary() -> anyhow::Result<PathBuf> {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    resolve_daemon_binary_with(
        std::env::var("MIUMIU_BIN").ok().as_deref(),
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).as_deref(),
        repo_root.as_deref(),
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    )
}

pub(crate) fn resolve_daemon_binary_with(
    explicit_bin: Option<&str>,
    current_exe: Option<&Path>,
    cargo_target_dir: Option<&Path>,
    repo_root: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    if let Some(explicit) = explicit_bin.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(explicit);
        anyhow::ensure!(
            candidate.is_file(),
            "MIUMIU_BIN points to missing file `{}`",
            candidate.display()
        );
        return Ok(candidate);
    }
    if let Some(exe) = current_exe.filter(|e| {
        e.file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| matches!(s, "miumiu" | "miumiu-desktop"))
            && is_executable_file(e)
    }) {
        return Ok(exe.to_path_buf());
    }
    let current_canon = current_exe.and_then(|p| std::fs::canonicalize(p).ok());
    let valid_candidate = |p: &Path| {
        is_executable_file(p)
            && current_exe.is_none_or(|exe| {
                p != exe
                    && match (std::fs::canonicalize(p).ok(), &current_canon) {
                        (Some(a), Some(b)) => a != *b,
                        _ => true,
                    }
            })
    };

    let mut candidates = Vec::new();
    if let Some(dir) = current_exe.and_then(Path::parent) {
        candidates.push(dir.join("miumiu"));
        if let Some(contents) = dir.parent() {
            candidates.push(contents.join("Resources/miumiu"));
        }
    }
    for root in cargo_target_dir
        .filter(|p| !p.as_os_str().is_empty())
        .into_iter()
        .map(Path::to_path_buf)
        .chain(repo_root.map(|r| r.join("target")))
    {
        if let Some(built) = [
            "release/miumiu-desktop",
            "debug/miumiu-desktop",
            "release/miumiu",
            "debug/miumiu",
        ]
        .into_iter()
        .map(|rel| root.join(rel))
        .filter(|p| is_executable_file(p))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH))
        {
            candidates.push(built);
        }
    }
    if let Some(path) = path_env {
        candidates.extend(std::env::split_paths(path).map(|d| d.join("miumiu")));
    }
    if let Some(home) = home_dir {
        candidates.push(home.join(".cargo/bin/miumiu"));
    }
    candidates.extend([PathBuf::from("/opt/homebrew/bin/miumiu"), PathBuf::from("/usr/local/bin/miumiu")]);

    candidates
        .into_iter()
        .find(|c| valid_candidate(c))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not locate the `miumiu` daemon binary; build it with `cargo build --bin miumiu`, install it on PATH, or set MIUMIU_BIN"
            )
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tests::{json_http_response, read_http_request, setup_host_paths};
    use miumiu_contracts::daemon::MEMORY_OPERATOR_CAPABILITY_HEADER;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn stop_running_daemon_reaps_spawned_child_instead_of_timing_out_on_zombie() {
        let dir = std::env::temp_dir().join(format!("miumiu-host-reap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        std::fs::write(&paths.pid_file, format!("{pid}\n")).unwrap();
        drop(SpawnedDaemonChild::new(child));

        let host = LocalDaemonHost::with_paths(paths.clone());
        let started = Instant::now();
        host.stop_running_daemon().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!is_pid_alive(pid) && !Path::new(&paths.pid_file).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawned_unverified_daemon_is_terminated_without_looping() {
        let (dir, paths, _cap) = setup_host_paths("miumiu-host-spawn-unverified");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            &paths.config,
            json!({ "daemon": { "port": port, "authToken": "bearer-secret-token" } }).to_string(),
        )
        .unwrap();

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let leaked = Arc::new(AtomicBool::new(false));
        let leaked_srv = Arc::clone(&leaked);
        let task_slot: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>> = Default::default();
        let task_slot_cb = Arc::clone(&task_slot);
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_cb = Arc::clone(&spawns);
        let spawned_pid = Arc::new(AtomicU32::new(0));
        let pid_cb = Arc::clone(&spawned_pid);
        let pid_file = paths.pid_file.clone();
        let rx_cell = std::sync::Mutex::new(Some(shutdown_rx));

        let host = LocalDaemonHost::with_paths(paths.clone());
        let err = host
            .ensure_control_connection_with(move || {
                spawns_cb.fetch_add(1, Ordering::SeqCst);
                let child = Command::new("/bin/sleep")
                    .arg("60")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let cpid = child.id();
                pid_cb.store(cpid, Ordering::SeqCst);
                std::fs::write(&pid_file, format!("{cpid}\n")).unwrap();

                let (ready_tx, ready_rx) = std::sync::mpsc::channel();
                let leaked_s = Arc::clone(&leaked_srv);
                let mut rx = rx_cell.lock().unwrap().take().unwrap();
                *task_slot_cb.lock().unwrap() = Some(crate::tokio_rt().spawn(async move {
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
                    ready_tx.send(()).unwrap();
                    loop {
                        let mut sock = tokio::select! {
                            _ = &mut rx => break,
                            acc = listener.accept() => acc.unwrap().0,
                        };
                        let req = read_http_request(&mut sock).await;
                        if req.header(MEMORY_OPERATOR_CAPABILITY_HEADER).is_some()
                            || req.header("authorization").is_some()
                            || req.path != "/health"
                        {
                            leaked_s.store(true, Ordering::SeqCst);
                        }
                        let resp = json_http_response(
                            &json!({ "status": "setup", "version": "0.1.0", "pid": cpid }),
                            "",
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                }));
                ready_rx.recv().unwrap();
                Ok((PathBuf::from("/tmp/outdated-miumiu-bin"), child))
            })
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("identity proof") && msg.contains("/tmp/outdated-miumiu-bin"));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(!is_pid_alive(spawned_pid.load(Ordering::SeqCst)));
        assert!(!Path::new(&paths.pid_file).exists() && !leaked.load(Ordering::SeqCst));

        let _ = shutdown_tx.send(());
        if let Some(h) = task_slot.lock().unwrap().take() {
            crate::tokio_rt().block_on(h).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
