pub(crate) use crate::rpc::setup::*;
use plugin_config::RuntimePaths;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Keep the port reserved while draining onboarding and starting the kernel.
/// Completing setup cancels only this child, while shutdown cancels both.
pub(crate) async fn serve_until_configured(
    paths: &RuntimePaths,
    listener: TcpListener,
    configured: CancellationToken,
) -> anyhow::Result<TcpListener> {
    let router = super::v2::setup_router(paths, configured.clone())?;
    let retained = listener.into_std()?;
    let socket = TcpListener::from_std(retained.try_clone()?)?;
    axum::serve(socket, router)
        .with_graceful_shutdown(configured.cancelled_owned())
        .await?;
    Ok(TcpListener::from_std(retained)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn poll_ok(port: u16) -> bool {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        for _ in 0..100 {
            if http
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        false
    }

    async fn free_port() -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_listener_authenticates_and_hands_off_both_apply_and_skip() {
        for is_skip in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
            paths.bootstrap_directories().unwrap();
            let port = free_port().await;
            let peer = crate::mcp::client::testing::echo_server().await;
            let config =
                json!({"daemon":{"port":port}, "mcp":{"servers":{"echo":{"url":peer.url}}}});
            std::fs::write(&paths.config, config.to_string()).unwrap();
            let skill = std::path::Path::new(&paths.skills_dir).join("demo");
            std::fs::create_dir(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), "Demo").unwrap();

            let shutdown = CancellationToken::new();
            let server = tokio::spawn(crate::daemon::r#loop::run_daemon_loop(
                paths.clone(),
                shutdown.clone(),
            ));
            assert!(poll_ok(port).await);
            assert!(!std::path::Path::new(&paths.store_dir).exists());
            assert!(crate::composition::reset::retire_state(&paths).is_err());
            let url = format!("http://127.0.0.1:{port}");
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let unauth = http
                .post(format!("{url}/v2/setup"))
                .header(
                    miumiu_client::API_VERSION_HEADER,
                    miumiu_client::API_VERSION,
                )
                .json(&choices())
                .send()
                .await
                .unwrap();
            assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
            let client = miumiu_client::Client::connect(&paths).await.unwrap();
            assert!(client.setup_status().await.unwrap().needs_setup);
            let res = if is_skip {
                client.skip_setup().await.unwrap()
            } else {
                client.setup(&choices()).await.unwrap()
            };
            assert!(res.saved && !res.restart_required);
            // The client command deadline covers first-open fsyncs and MCP
            // startup while the reserved socket waits for the new router.
            let bootstrap = client.bootstrap().await.unwrap();
            assert_eq!(bootstrap.chat_route.is_none(), is_skip);
            assert_eq!(bootstrap.skills[0].id, "demo");
            assert!(bootstrap.mcp[0].connected);
            assert_eq!(bootstrap.mcp[0].tool_count, 1);
            assert!(!client.setup_status().await.unwrap().needs_setup);
            assert_eq!(
                client.health().await.unwrap().api_version,
                miumiu_client::API_VERSION
            );
            let capability =
                miumiu_client::daemon::read_capability(&paths.memory_operator_capability())
                    .unwrap();
            for prefix in ["v1", "v3"] {
                let response = http
                    .get(format!("{url}/{prefix}/bootstrap"))
                    .header(
                        miumiu_client::daemon::MEMORY_OPERATOR_CAPABILITY_HEADER,
                        &capability,
                    )
                    .header(
                        miumiu_client::API_VERSION_HEADER,
                        miumiu_client::API_VERSION,
                    )
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
            }
            assert!(std::path::Path::new(&paths.store_dir)
                .join("version")
                .exists());
            crate::composition::reset::check_store_formats(&paths).unwrap();
            use futures::StreamExt;
            let mut inbox = client.inbox(None);
            assert!(inbox.next().await.unwrap().unwrap().is_snapshot());
            shutdown.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(!std::path::Path::new(&paths.pid_file).exists());
            crate::composition::reset::retire_state(&paths).unwrap();
        }
    }
}
