use crate::composition::{reset, Composition};
use anyhow::{Context, Result};
use plugin_config::RuntimePaths;
use std::{future::IntoFuture, io::Write, net::Ipv4Addr, sync::Arc};
use tokio::{
    net::TcpListener,
    signal::unix::{signal, SignalKind},
};
use tokio_util::sync::CancellationToken;

pub async fn run_daemon_loop(paths: RuntimePaths, shutdown: CancellationToken) -> Result<()> {
    std::fs::create_dir_all(&paths.root)?;
    let _lease = reset::state_lease(&paths)?;
    paths.bootstrap_directories()?;
    reset::check_store_formats(&paths)?;
    if let Some(pid) = super::service::service_status(&paths).pid {
        anyhow::bail!("daemon already running (pid {pid})");
    }

    let pid = std::process::id();
    let mut pid_file = tempfile::NamedTempFile::new_in(&paths.run_dir)?;
    writeln!(pid_file, "{pid}")?;
    pid_file.persist(&paths.pid_file)?;
    let result = serve(&paths, shutdown).await;
    miumiu_client::daemon::try_remove_pid_file_if_matches(paths.pid_file.as_ref(), pid);
    result
}

async fn serve(paths: &RuntimePaths, shutdown: CancellationToken) -> Result<()> {
    let mut reload = signal(SignalKind::hangup())?;
    let validation = super::setup::validate_runtime_configuration(paths);
    // Provider setup cannot repair a typo in a feature grant.
    if let Err(reason) = &validation {
        if matches!(
            reason.downcast_ref(),
            Some(plugin_config::ConfigError::UnknownFeature { .. })
        ) {
            return validation;
        }
    }
    let config = plugin_config::load_daemon_config(paths)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.port)).await?;
    let listener = match validation {
        Ok(()) => listener,
        Err(reason) => {
            tracing::warn!("serving setup until configuration is ready: {reason:#}");
            super::setup::serve_until_configured(paths, listener, shutdown.child_token()).await?
        }
    };
    if shutdown.is_cancelled() {
        return Ok(());
    }

    let app = Arc::new(Composition::start(paths).await?);
    let result = serve_kernel(&app, listener, shutdown, &mut reload).await;
    let cleanup = app.shutdown_shared().await;
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("shutdown also failed: {cleanup:#}")))
        }
        (server, shutdown) => server.and(shutdown),
    }
}

async fn serve_kernel(
    app: &Arc<Composition>,
    listener: TcpListener,
    shutdown: CancellationToken,
    reload: &mut tokio::signal::unix::Signal,
) -> Result<()> {
    let router = super::v2::router(app.clone())?;
    let stop = app.cancellation();
    tracing::info!("miumiu daemon started on {}", listener.local_addr()?);
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        tokio::select! {
            _ = shutdown.cancelled() => stop.cancel(),
            _ = stop.cancelled() => {}
        }
    });
    let serving = server.into_future();
    tokio::pin!(serving);
    loop {
        tokio::select! {
            result = &mut serving => {
                result.context("serving API 3")?;
                anyhow::ensure!(!app.kernel().is_stopped(), crate::kernel::Error::Stopped);
                return Ok(());
            }
            Some(()) = reload.recv() => {
                match app.update_settings(|| app.reload_providers(false)) {
                    Ok(()) => tracing::info!("provider configuration reloaded"),
                    Err(error) => tracing::warn!("configuration reload failed: {error:#}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[tokio::test]
    async fn store_failure_retires_the_listener_and_next_start_reads_durable_state() {
        use tokio::time::{timeout, Duration};

        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        crate::daemon::setup::persist_skip_setup(&paths).unwrap();
        let app = Arc::new(Composition::start(&paths).await.unwrap());
        let saved = app
            .create_project("durable".into(), None, None)
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let signal = CancellationToken::new();
        let host = app.clone();
        let shutdown = signal.clone();
        let server = tokio::spawn(async move {
            let mut reload = tokio::signal::unix::signal(SignalKind::hangup())?;
            serve_kernel(&host, listener, shutdown, &mut reload).await
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let health = http
            .get(format!("http://{address}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);

        // Keep a router alive independently of the listener, as an already
        // accepted connection would be during graceful shutdown.
        let draining = crate::daemon::v2::router(app.clone()).unwrap();
        app.kernel().inject_read_failure().await;
        let error = timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(crate::kernel::Error::Stopped)
        ));
        assert!(!signal.is_cancelled());
        assert!(app.cancellation().is_cancelled());
        assert!(tokio::net::TcpStream::connect(address).await.is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let done = CancellationToken::new();
        let finish = done.clone();
        let drain = tokio::spawn(async move {
            axum::serve(listener, draining)
                .with_graceful_shutdown(finish.cancelled_owned())
                .await
                .unwrap();
        });
        let health = http
            .get(format!("http://{address}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            health.json::<miumiu_client::Health>().await.unwrap().status,
            "stopped"
        );
        done.cancel();
        drain.await.unwrap();
        app.shutdown_shared().await.unwrap();

        let restarted = Composition::start(&paths).await.unwrap();
        assert_eq!(restarted.projects().await.unwrap()[0].record, saved.record);
        restarted.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_profile_features_fail_before_serving_setup() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let config = serde_json::json!({
            "llm": { "providers": {}, "routing": {} },
            "agents": { "defaultProfile": "reader", "profiles": {
                "reader": { "id": "reader", "revision": 1, "features": [{ "feature": "workspace/reed" }] }
            } }
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();
        let shutdown = CancellationToken::new();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_daemon_loop(paths.clone(), shutdown),
        )
        .await
        .expect("invalid grants must not wait for setup");
        let error = outcome.unwrap_err();
        assert!(error.to_string().contains("workspace/reed"), "{error}");
        assert!(!Path::new(&paths.pid_file).exists());
        assert!(!paths.memory_operator_capability().exists());
        assert_eq!(std::fs::read_dir(&paths.state_dir).unwrap().count(), 0);
    }
}
