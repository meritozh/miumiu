use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use miumiu_contracts::daemon::{
    read_capability, reap_spawned_children, verify_daemon_identity_proof, SetupProviderOption,
    SpawnedDaemonChild, DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER, DAEMON_HEALTH_NONCE_HEADER,
    DAEMON_IDENTITY_PROOF_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use plugin_config::{load_daemon_config, RuntimePaths};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{DaemonConnection, DaemonHost, LaunchState};

const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(10);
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

/// Default [`DaemonHost`] implementation for standalone NSH runs (`nsh run`,
/// `nsh dev`, `nsh package`, and `miumiu-desktop`).
///
/// Connects to an already-running `miumiu` daemon for the resolved data root or
/// spawns `miumiu service start --foreground` and delegates setup status,
/// setup validation/persistence, and runtime startup over localhost HTTP.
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
        self.paths.bootstrap_directories()?;
        let (port, auth_token) = read_daemon_endpoint(&self.paths)?;
        let http = build_control_http_client()?;

        run_sync_future(async {
            if let Some(found) =
                try_existing_daemon(&http, port, auth_token.as_deref(), &self.paths).await?
            {
                return Ok(found);
            }

            reap_spawned_children();
            if let Some(pid) = read_pid_file(&self.paths) {
                if is_pid_alive(pid) {
                    let wait_deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < wait_deadline && is_pid_alive(pid) {
                        if let Some(found) =
                            try_existing_daemon(&http, port, auth_token.as_deref(), &self.paths)
                                .await?
                        {
                            return Ok(found);
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        reap_spawned_children();
                    }
                }
            }

            let exe = resolve_daemon_binary()?;
            let mut child = SpawnedDaemonChild::new(spawn_daemon_process(&exe, &self.paths)?);
            let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
            while Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    if let Some(found) =
                        try_existing_daemon(&http, port, auth_token.as_deref(), &self.paths)
                            .await?
                    {
                        return Ok(found);
                    }
                    let tail = read_log_tail(Path::new(&self.paths.daemon_log));
                    anyhow::bail!(
                        "miumiu daemon exited early ({status}){}",
                        if tail.is_empty() {
                            String::new()
                        } else {
                            format!(":\n{tail}")
                        }
                    );
                }
                if let Some(found) =
                    try_existing_daemon(&http, port, auth_token.as_deref(), &self.paths).await?
                {
                    return Ok(found);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let tail = read_log_tail(Path::new(&self.paths.daemon_log));
            anyhow::bail!(
                "miumiu daemon did not become ready on port {port} within {}s{}",
                DAEMON_STARTUP_TIMEOUT.as_secs(),
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(":\n{tail}")
                }
            )
        })
    }

    fn stop_running_daemon(&self) -> anyhow::Result<()> {
        let Some(pid) = read_pid_file(&self.paths) else {
            return Ok(());
        };
        reap_spawned_children();
        if !is_pid_alive(pid) {
            try_remove_pid_file_if_matches(&self.paths, pid);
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
            let deadline = Instant::now() + DAEMON_STOP_TIMEOUT;
            while Instant::now() < deadline {
                reap_spawned_children();
                if !is_pid_alive(pid) {
                    try_remove_pid_file_if_matches(&self.paths, pid);
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            anyhow::bail!("timed out waiting for miumiu daemon (pid {pid}) to exit after setup");
        }
        #[cfg(not(unix))]
        {
            anyhow::bail!("daemon restart after setup requires Unix signal support");
        }
    }
    fn post_setup_action(
        &self,
        conn: &DaemonConnection,
        path: &str,
        request_body: &Value,
    ) -> anyhow::Result<Value> {
        let http = build_control_http_client()?;
        let resp_val = run_sync_future(async {
            let mut builder = http
                .post(format!("{}{path}", conn.base_url))
                .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
                .header(
                    MEMORY_OPERATOR_CAPABILITY_HEADER,
                    &conn.memory_operator_capability,
                )
                .json(request_body);
            if let Some(ref token) = conn.auth_token {
                builder = builder.bearer_auth(token);
            }
            let resp = builder.send().await?;
            decode_json_response(resp).await
        })?;

        let parsed: SetupResponsePayload = serde_json::from_value(resp_val.clone())
            .with_context(|| format!("invalid {path} response"))?;
        if !parsed.saved {
            return Ok(resp_val);
        }
        if parsed.restart_required {
            self.stop_running_daemon()?;
            let _ = self.ensure_daemon()?;
        } else {
            run_sync_future(wait_for_bootstrap(&http, conn))?;
        }
        Ok(json!({ "saved": true, "restartRequired": false }))
    }
}

impl DaemonHost for LocalDaemonHost {
    fn data_root(&self) -> String {
        self.paths.root.clone()
    }

    fn config_needs_setup(&self) -> bool {
        self.launch_state().map(|s| s.needs_setup).unwrap_or(true)
    }

    fn setup_providers(&self) -> Vec<SetupProviderOption> {
        self.launch_state()
            .map(|s| s.setup_providers)
            .unwrap_or_else(|_| fallback_setup_providers())
    }

    fn initial_appearance(&self) -> String {
        read_configured_appearance(&self.paths)
    }

    fn launch_state(&self) -> anyhow::Result<LaunchState> {
        let (_conn, health_status, status) = self.ensure_control_connection()?;
        let needs_setup = match status.needs_setup {
            Some(flag) => flag || health_status == "setup",
            None => true,
        };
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
        let http = build_control_http_client()?;
        run_sync_future(wait_for_bootstrap(&http, &conn))?;
        Ok(conn)
    }

    fn submit_setup(&self, payload: Value) -> anyhow::Result<Value> {
        let (conn, _, status) = self.ensure_control_connection()?;
        let providers = if status.setup_providers.is_empty() {
            fallback_setup_providers()
        } else {
            status.setup_providers
        };

        let provider_id = payload
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("missing provider")?;
        let api_key = payload
            .get("apiKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let base_url = payload
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let default_model = providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| p.default_model.as_str())
            .unwrap_or("");
        let model = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_model);
        anyhow::ensure!(!model.is_empty(), "missing model");

        let add_cua_mcp = payload
            .get("addCuaMcp")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cua_path = payload
            .get("cuaPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| add_cua_mcp.then(detect_cua_driver).flatten());

        let request_body = json!({
            "provider": provider_id,
            "apiKey": api_key,
            "baseUrl": base_url,
            "model": model,
            "addCuaMcp": add_cua_mcp,
            "cuaPath": cua_path,
        });

        self.post_setup_action(&conn, "/v1/setup", &request_body)
    }

    fn skip_setup(&self) -> anyhow::Result<Value> {
        let (conn, _, _) = self.ensure_control_connection()?;
        self.post_setup_action(&conn, "/v1/setup/skip", &json!({}))
    }
}

fn run_sync_future<F>(fut: F) -> F::Output
where
    F: Future,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(fut),
        Err(_) => crate::tokio_rt().block_on(fut),
    }
}

fn read_daemon_endpoint(paths: &RuntimePaths) -> anyhow::Result<(u16, Option<String>)> {
    let config = load_daemon_config(paths).map_err(|e| anyhow::anyhow!("{e}"))?;
    let auth_token = config.auth_token.or_else(|| {
        std::env::var("MIUMIU_DAEMON_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
    });
    Ok((config.port, auth_token))
}

fn read_configured_appearance(paths: &RuntimePaths) -> String {
    std::fs::read_to_string(&paths.config)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|val| {
            val.get("desktop")
                .and_then(|d| d.get("appearance"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|s| matches!(s.as_str(), "system" | "light" | "dark"))
        .unwrap_or_else(|| "system".to_string())
}

fn fallback_setup_providers() -> Vec<SetupProviderOption> {
    vec![
        SetupProviderOption {
            id: "codex".into(),
            label: "Codex (ChatGPT)".into(),
            uses_subscription: true,
            default_base_url: String::new(),
            default_model: "gpt-5.4".into(),
        },
        SetupProviderOption {
            id: "custom".into(),
            label: "Custom Responses".into(),
            uses_subscription: false,
            default_base_url: String::new(),
            default_model: "ark/seed-evolving".into(),
        },
        SetupProviderOption {
            id: "anthropic".into(),
            label: "Anthropic".into(),
            uses_subscription: false,
            default_base_url: "https://api.anthropic.com".into(),
            default_model: "claude-sonnet-4-5".into(),
        },
        SetupProviderOption {
            id: "openai".into(),
            label: "OpenAI".into(),
            uses_subscription: false,
            default_base_url: "https://api.openai.com/v1".into(),
            default_model: "gpt-4o".into(),
        },
        SetupProviderOption {
            id: "openrouter".into(),
            label: "OpenRouter".into(),
            uses_subscription: false,
            default_base_url: "https://openrouter.ai/api/v1".into(),
            default_model: "z-ai/glm-4.5-air:free".into(),
        },
        SetupProviderOption {
            id: "deepseek".into(),
            label: "DeepSeek".into(),
            uses_subscription: false,
            default_base_url: "https://api.deepseek.com".into(),
            default_model: "deepseek-chat".into(),
        },
        SetupProviderOption {
            id: "zai".into(),
            label: "Z.AI".into(),
            uses_subscription: false,
            default_base_url: "https://api.z.ai/api/paas/v4".into(),
            default_model: "glm-4.7".into(),
        },
        SetupProviderOption {
            id: "zai-anthropic".into(),
            label: "Z.AI Anthropic".into(),
            uses_subscription: false,
            default_base_url: "https://api.z.ai/api/anthropic".into(),
            default_model: "glm-4.7".into(),
        },
    ]
}

fn detect_cua_driver() -> Option<String> {
    let macos_path = Path::new("/Applications/CuaDriver.app/Contents/MacOS/cua-driver");
    if macos_path.is_file() {
        return Some(macos_path.to_string_lossy().into_owned());
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("cua-driver");
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn build_control_http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(CONTROL_HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .context("failed to build daemon control HTTP client")
}

async fn try_existing_daemon(
    http: &reqwest::Client,
    port: u16,
    auth_token: Option<&str>,
    paths: &RuntimePaths,
) -> anyhow::Result<Option<(DaemonConnection, String, ControlStatusPayload)>> {
    let Ok(capability) = read_capability(&paths.memory_operator_capability()) else {
        return Ok(None);
    };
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
    if health_resp.status() != reqwest::StatusCode::OK {
        anyhow::bail!(
            "refusing to connect to listener on 127.0.0.1:{port}: /health returned HTTP {}",
            health_resp.status().as_u16()
        );
    }
    let proof = health_resp
        .headers()
        .get(DAEMON_IDENTITY_PROOF_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    anyhow::ensure!(
        verify_daemon_identity_proof(
            &capability,
            DAEMON_API_VERSION,
            &paths.root,
            &nonce,
            proof,
        ),
        "refusing to connect to unverified listener on 127.0.0.1:{port}: daemon identity proof missing or invalid"
    );
    let health_json = health_resp
        .json::<Value>()
        .await
        .context("invalid daemon /health payload")?;
    let health_status = health_json
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "ok" | "setup"))
        .map(str::to_owned)
        .context("unexpected daemon /health status")?;

    let conn = DaemonConnection {
        base_url,
        auth_token: auth_token.map(str::to_owned),
        memory_operator_capability: capability,
        data_root: paths.root.clone(),
    };
    // Treat transient /v1/setup/status errors during startup as not-ready,
    // while immediately failing if another daemon's API version or data root is on the port.
    let Some(status) = try_fetch_control_status_async(http, &conn).await else {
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

async fn try_fetch_control_status_async(
    http: &reqwest::Client,
    conn: &DaemonConnection,
) -> Option<ControlStatusPayload> {
    let mut builder = http
        .get(format!("{}/v1/setup/status", conn.base_url))
        .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
        .header(
            MEMORY_OPERATOR_CAPABILITY_HEADER,
            &conn.memory_operator_capability,
        );
    if let Some(ref token) = conn.auth_token {
        builder = builder.bearer_auth(token);
    }
    let resp = builder.send().await.ok()?;
    let val = decode_json_response(resp).await.ok()?;
    serde_json::from_value(val).ok()
}

async fn wait_for_bootstrap(
    http: &reqwest::Client,
    conn: &DaemonConnection,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
    loop {
        let mut builder = http
            .get(format!("{}/v1/bootstrap", conn.base_url))
            .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
            .header(
                MEMORY_OPERATOR_CAPABILITY_HEADER,
                &conn.memory_operator_capability,
            );
        if let Some(ref token) = conn.auth_token {
            builder = builder.bearer_auth(token);
        }
        match builder.send().await {
            Ok(resp) if resp.status().is_success() => {
                let val = decode_json_response(resp).await?;
                let boot: BootstrapIdentity =
                    serde_json::from_value(val).context("invalid /v1/bootstrap response")?;
                anyhow::ensure!(
                    boot.api_version == DAEMON_API_VERSION,
                    "daemon API version mismatch"
                );
                anyhow::ensure!(
                    boot.data_root == conn.data_root,
                    "daemon owns data root `{}`, expected `{}`",
                    boot.data_root,
                    conn.data_root
                );
                return Ok(());
            }
            Ok(resp) => {
                let status_code = resp.status();
                if let Ok(health) = http.get(format!("{}/health", conn.base_url)).send().await {
                    if let Ok(val) = health.json::<Value>().await {
                        anyhow::ensure!(
                            val.get("status").and_then(Value::as_str) != Some("setup"),
                            "daemon requires configuration; complete setup first"
                        );
                    }
                }
                if Instant::now() >= deadline {
                    anyhow::bail!("daemon /v1/bootstrap returned HTTP {}", status_code.as_u16());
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

async fn decode_json_response(resp: reqwest::Response) -> anyhow::Result<Value> {
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            if let Some(msg) = val.get("error").and_then(Value::as_str) {
                anyhow::bail!("HTTP {}: {msg}", status.as_u16());
            }
        }
        anyhow::bail!("HTTP {}: {}", status.as_u16(), text.trim());
    }
    serde_json::from_str(&text).with_context(|| format!("invalid daemon JSON response: {text}"))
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
        .arg("service")
        .arg("start")
        .arg("--foreground")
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

fn read_pid_file(paths: &RuntimePaths) -> Option<u32> {
    std::fs::read_to_string(&paths.pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn try_remove_pid_file_if_matches(paths: &RuntimePaths, pid: u32) {
    if let Ok(contents) = std::fs::read_to_string(&paths.pid_file) {
        if contents.trim().parse::<u32>().ok() == Some(pid) {
            let _ = std::fs::remove_file(&paths.pid_file);
        }
    }
}

fn is_pid_alive(pid: u32) -> bool {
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

fn read_log_tail(path: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() || buf.is_empty() {
        return String::new();
    }
    let start = buf.len().saturating_sub(DAEMON_LOG_TAIL_BYTES);
    String::from_utf8_lossy(&buf[start..]).trim().to_string()
}

pub(crate) fn resolve_daemon_binary() -> anyhow::Result<PathBuf> {
    let explicit_bin = std::env::var("MIUMIU_BIN").ok();
    let current_exe = std::env::current_exe().ok();
    let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let path_env = std::env::var_os("PATH");
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);

    resolve_daemon_binary_with(
        explicit_bin.as_deref(),
        current_exe.as_deref(),
        cargo_target_dir.as_deref(),
        repo_root.as_deref(),
        path_env.as_deref(),
        home_dir.as_deref(),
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

    let current_canon = current_exe.and_then(|p| std::fs::canonicalize(p).ok());
    let is_current_exe = |candidate: &Path| -> bool {
        let Some(exe) = current_exe else {
            return false;
        };
        if candidate == exe {
            return true;
        }
        match (std::fs::canonicalize(candidate).ok(), &current_canon) {
            (Some(a), Some(b)) => a == *b,
            _ => false,
        }
    };

    if let Some(exe) = current_exe {
        if let Some(exe_dir) = exe.parent() {
            let beside = exe_dir.join("miumiu");
            if is_executable_file(&beside) && !is_current_exe(&beside) {
                return Ok(beside);
            }
            if let Some(contents) = exe_dir.parent() {
                let resources = contents.join("Resources/miumiu");
                if is_executable_file(&resources) && !is_current_exe(&resources) {
                    return Ok(resources);
                }
            }
        }
    }

    let mut target_roots = Vec::new();
    if let Some(dir) = cargo_target_dir.filter(|p| !p.as_os_str().is_empty()) {
        target_roots.push(dir.to_path_buf());
    }
    if let Some(root) = repo_root {
        target_roots.push(root.join("target"));
    }
    for target_root in target_roots {
        if let Some(built) =
            newest_executable(&[target_root.join("debug/miumiu"), target_root.join("release/miumiu")])
        {
            if !is_current_exe(&built) {
                return Ok(built);
            }
        }
    }

    if let Some(path) = path_env {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join("miumiu");
            if is_executable_file(&candidate) && !is_current_exe(&candidate) {
                return Ok(candidate);
            }
        }
    }

    if let Some(home) = home_dir {
        let cargo_bin = home.join(".cargo/bin/miumiu");
        if is_executable_file(&cargo_bin) && !is_current_exe(&cargo_bin) {
            return Ok(cargo_bin);
        }
    }

    for sys_path in ["/opt/homebrew/bin/miumiu", "/usr/local/bin/miumiu"] {
        let candidate = Path::new(sys_path);
        if is_executable_file(candidate) && !is_current_exe(candidate) {
            return Ok(candidate.to_path_buf());
        }
    }

    if let Some(exe) = current_exe {
        if let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) {
            if matches!(stem, "miumiu" | "miumiu-desktop") && is_executable_file(exe) {
                return Ok(exe.to_path_buf());
            }
        }
    }

    anyhow::bail!(
        "could not locate the `miumiu` daemon binary; build it with `cargo build --bin miumiu`, install it on PATH, or set MIUMIU_BIN"
    )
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

fn newest_executable(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .filter(|path| is_executable_file(path))
        .max_by_key(|path| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        })
        .cloned()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
            .expect("spawn sleep");
        let pid = child.id();
        std::fs::write(&paths.pid_file, format!("{pid}\n")).unwrap();

        // Drop the SpawnedDaemonChild just as ensure_control_connection does once ready.
        drop(SpawnedDaemonChild::new(child));

        let host = LocalDaemonHost::with_paths(paths.clone());
        let started = Instant::now();
        host.stop_running_daemon().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stop_running_daemon took too long: {:?}",
            started.elapsed()
        );
        assert!(!is_pid_alive(pid));
        assert!(!Path::new(&paths.pid_file).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
