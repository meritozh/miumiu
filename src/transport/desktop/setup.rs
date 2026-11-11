//! First-run setup. The screen owns login and daemon-setup tasks so leaving
//! the wizard cancels and joins their workers.
use super::setup_job::SetupJob;
use crate::{
    daemon::{client::DaemonClient, protocol::SetupRequest, setup::setup_providers},
    llm::{codex, types::ProviderId},
    memory::paths::RuntimePaths,
    transport::setup::{default_model_for, detect_cua_driver},
};
use miumiu_ui as ui;
use nsh_core::prelude::*;
use std::{future::Future, path::PathBuf, rc::Rc};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Welcome,
    Provider,
    Credentials,
    Model,
    ComputerUse,
    Ready,
}

struct Wizard {
    owner: Owner,
    paths: RuntimePaths,
    step: Signal<Step>,
    provider: Signal<ProviderId>,
    key: Signal<String>,
    base_url: Signal<String>,
    model: Signal<String>,
    cua_path: Option<PathBuf>,
    add_cua: Signal<bool>,
    busy: Signal<bool>,
    error: Signal<Option<String>>,
    ready: Rc<dyn Fn()>,
}

impl Wizard {
    fn choose(&self, provider: ProviderId) {
        if self.provider.get_untracked() != provider {
            self.provider.set(provider);
            self.key.set(String::new());
            self.base_url.set(String::new());
            self.model.set(String::new());
            self.error.set(None);
        }
    }

    fn model_step(&self) {
        if self.model.get_untracked().trim().is_empty() {
            self.model
                .set(default_model_for(self.provider.get_untracked()).into());
        }
        self.step.set(Step::Model);
    }

    fn next(&self) {
        if self.busy.get_untracked() {
            return;
        }
        self.error.set(None);
        match self.step.get_untracked() {
            Step::Welcome => self.step.set(Step::Provider),
            Step::Provider => self.step.set(Step::Credentials),
            Step::Credentials => {
                if self.provider.get_untracked() == ProviderId::Custom
                    && self.base_url.get_untracked().trim().is_empty()
                {
                    self.error
                        .set(Some("请输入 Responses API 服务地址。".into()));
                } else {
                    self.model_step();
                }
            }
            Step::Model => {
                if self.model.get_untracked().trim().is_empty() {
                    self.model
                        .set(default_model_for(self.provider.get_untracked()).into());
                }
                self.step.set(Step::ComputerUse);
            }
            Step::ComputerUse => self.step.set(Step::Ready),
            Step::Ready => self.finish(),
        }
    }

    fn back(&self) {
        if self.busy.get_untracked() {
            return;
        }
        self.error.set(None);
        self.step.set(match self.step.get_untracked() {
            Step::Welcome | Step::Provider => Step::Welcome,
            Step::Credentials => Step::Provider,
            Step::Model => Step::Credentials,
            Step::ComputerUse => Step::Model,
            Step::Ready => Step::ComputerUse,
        });
    }

    fn job<F: Future<Output = anyhow::Result<()>> + Send + 'static>(
        &self,
        run: impl FnOnce(CancellationToken) -> F + Send + 'static,
        complete: impl FnOnce() + 'static,
    ) {
        if self.busy.get_untracked() {
            return;
        }
        self.error.set(None);
        let (job, result) = match SetupJob::start(run) {
            Ok(pair) => pair,
            Err(error) => {
                self.error.set(Some(error.to_string()));
                return;
            }
        };
        let (busy, error) = (self.busy, self.error);
        busy.set(true);
        self.owner.run(move || {
            spawn(async move {
                let result = result
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("设置连接已关闭")));
                drop(job);
                busy.set(false);
                match result {
                    Ok(()) => complete(),
                    Err(err) => error.set(Some(err.to_string())),
                }
            });
        });
    }

    fn connect_codex(self: &Rc<Self>) {
        let wizard = self.clone();
        self.job(
            |stop| async move {
                let binary =
                    codex::binary().ok_or_else(|| anyhow::anyhow!("请先安装 Codex CLI。"))?;
                let mut child = tokio::process::Command::new(binary)
                    .arg("login")
                    .kill_on_drop(true)
                    .spawn()?;
                let status = tokio::select! {
                    _ = stop.cancelled() => {
                        child.kill().await?;
                        let _ = child.wait().await;
                        anyhow::bail!("已取消登录");
                    }
                    status = child.wait() => status?,
                };
                anyhow::ensure!(status.success(), "Codex login exited with {status}");
                anyhow::ensure!(codex::status().chatgpt_logged_in, "Codex 登录尚未完成。");
                Ok(())
            },
            move || wizard.model_step(),
        );
    }

    fn finish(&self) {
        let provider = self.provider.get_untracked();
        let request = SetupRequest {
            provider,
            api_key: self.key.get_untracked(),
            base_url: self.base_url.get_untracked(),
            model: self.model.get_untracked(),
            add_cua_mcp: self.add_cua.get_untracked(),
            cua_path: self.cua_path.clone(),
        };
        let paths = self.paths.clone();
        let ready = self.ready.clone();
        self.job(move |stop| async move {
            tokio::select! {
                _ = stop.cancelled() => anyhow::bail!("已取消设置"),
                outcome = async {
                    let client = DaemonClient::connect_for_setup(&paths).await?;
                    let result = client.apply_setup(&request).await?;
                    anyhow::ensure!(result.saved, "配置未保存。");
                    anyhow::ensure!(!result.restart_required, "配置已保存，请重启 daemon 使其生效。");
                    Ok(())
                } => outcome
            }
        }, move || ready());
    }

    fn step_body(self: &Rc<Self>) -> AnyElement {
        let provider = self.provider.get_untracked();
        let body = ui::column();
        match self.step.get() {
            Step::Welcome => body
                .child(ui::title("欢迎使用 MiuMiu"))
                .child(ui::muted("选择模型服务后，就可以开始本地聊天和工作。")),
            Step::Provider => body.child(ui::title("选择模型服务")).child(
                setup_providers()
                    .iter()
                    .map(|&provider| {
                        let wizard = self.clone();
                        let selected = self.provider;
                        ui::button(provider.as_route_name(), move || wizard.choose(provider))
                            .selected(move || selected.get() == provider)
                    })
                    .collect::<Vec<_>>(),
            ),
            Step::Credentials => {
                let body = body.child(ui::title("连接模型服务"));
                if provider.uses_subscription() {
                    let wizard = self.clone();
                    body.child(ui::muted("使用 Codex CLI 登录 ChatGPT 账户。"))
                        .child(
                            ui::button("连接 Codex", move || wizard.connect_codex())
                                .disabled(self.busy),
                        )
                } else {
                    body.child(ui::form::api_key_field(bound_input(self.key, "sk-…")))
                        .child(ui::form::field(
                            if provider == ProviderId::Custom {
                                "Responses API 地址"
                            } else {
                                "API 地址（可选）"
                            },
                            bound_input(self.base_url, "https://…"),
                        ))
                }
            }
            Step::Model => body.child(ui::title("选择模型")).child(ui::form::field(
                "模型名称",
                bound_input(self.model, default_model_for(provider)),
            )),
            Step::ComputerUse => {
                let body = body.child(ui::title("电脑操作"));
                if self.cua_path.is_some() {
                    body.child(ui::form::checkbox(
                        "将 cua-driver 添加为 MCP 服务",
                        self.add_cua,
                        |_| {},
                    ))
                } else {
                    body.child(ui::muted("未检测到 cua-driver，可以继续设置。"))
                }
            }
            Step::Ready => body.child(ui::title("确认配置")).child(ui::label(format!(
                "{} · {}",
                provider.as_route_name(),
                self.model.get_untracked()
            ))),
        }
        .into_element()
    }
}

fn bound_input(value: Signal<String>, hint: &'static str) -> Input {
    ui::input(hint)
        .default_value(value.get_untracked())
        .on_change(move |text: &str| value.set(text.into()))
}

pub(super) fn screen(paths: RuntimePaths, ready: impl Fn() + Clone + 'static) -> AnyElement {
    let wizard = Rc::new(Wizard {
        owner: Owner::current(),
        paths,
        step: signal(Step::Welcome),
        provider: signal(setup_providers()[0]),
        key: signal(String::new()),
        base_url: signal(String::new()),
        model: signal(String::new()),
        cua_path: detect_cua_driver(),
        add_cua: signal(false),
        busy: signal(false),
        error: signal(None),
        ready: Rc::new(ready),
    });
    let (body, back, next) = (wizard.clone(), wizard.clone(), wizard.clone());
    let (step, error, busy) = (wizard.step, wizard.error, wizard.busy);
    ui::page()
        .child(ui::toolbar().child(ui::title("MiuMiu 设置")))
        .child(
            ui::scroller().child(
                ui::form::setup_body()
                    .child(dynamic(move || body.step_body()))
                    .child(when(busy, move || {
                        ui::muted(if step.get_untracked() == Step::Ready {
                            "正在保存配置…"
                        } else {
                            "正在等待 Codex 登录…"
                        })
                    }))
                    .child(dynamic(move || error.get().map(ui::error)))
                    .child(
                        ui::row()
                            .child(
                                ui::button("上一步", move || back.back()).disabled(Prop::bind(
                                    move || busy.get() || step.get() == Step::Welcome,
                                )),
                            )
                            .child(dynamic(move || {
                                let wizard = next.clone();
                                ui::button(
                                    if step.get() == Step::Ready {
                                        "开始聊天"
                                    } else {
                                        "继续"
                                    },
                                    move || wizard.next(),
                                )
                                .disabled(busy)
                            })),
                    ),
            ),
        )
        .into_element()
}

#[cfg(all(test, feature = "provider-openrouter"))]
mod tests {
    use super::*;
    use crate::transport::desktop::{Desktop, DesktopProps};
    use nsh_core::element::Root;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;
    use serde_json::{json, Value};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headless_first_run_saves_the_selected_route_through_the_setup_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            &paths.config,
            json!({ "daemon": { "port": port } }).to_string(),
        )
        .unwrap();
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(crate::daemon::r#loop::run_daemon_loop(paths.clone(), stop));
        assert!(
            crate::daemon::client::poll_health(port, 10_000).await,
            "setup server did not bind"
        );
        let data_root = paths.root.clone();
        let root = Root::new::<Desktop>(move || DesktopProps {
            data_root: data_root.clone().into(),
        });
        let mut app = Headless::start(EngineConfig {
            viewport: size(px(800.), px(560.)),
            ..EngineConfig::new(root)
        })
        .unwrap();
        // Record only the native secure flag. The input value is never
        // part of an accessibility label or diagnostic.
        let secure_modes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = secure_modes.clone();
        app.observe(move |_, batch| {
            for item in &batch.items {
                if let nsh_core::MountItem::Input { config, .. } = item {
                    if config.placeholder == "sk-…" {
                        let mut modes = observed.lock().unwrap();
                        if modes.last() != Some(&config.secure) {
                            modes.push(config.secure);
                        }
                    }
                }
            }
        });
        app.wait_for("欢迎使用 MiuMiu").unwrap();
        app.press("继续").unwrap();
        app.press("label:openrouter").unwrap();
        app.press("继续").unwrap();
        app.type_text("label:API 密钥", "isolated-first-run-key")
            .unwrap();
        app.press("label:显示密钥").unwrap();
        assert!(!app
            .screen()
            .matches("label:isolated-first-run-key")
            .unwrap());
        app.press("label:显示密钥").unwrap();
        assert_eq!(*secure_modes.lock().unwrap(), [true, false, true]);
        app.press("继续").unwrap();
        app.clear("label:模型名称").unwrap();
        app.type_text("label:模型名称", "openai/gpt-5-chat")
            .unwrap();
        app.press("继续").unwrap();
        app.press("上一步").unwrap();
        app.press("继续").unwrap();
        app.press("继续").unwrap();
        app.wait_for("openrouter · openai/gpt-5-chat").unwrap();
        app.press("开始聊天").unwrap();
        // Setup validates the full provider catalog and commits the config
        // before acknowledging. Its worker runs on wall time, outside NSH.
        app.wait_for_within("已连接", std::time::Duration::from_secs(45))
            .unwrap();
        drop(app);
        shutdown.send(true).unwrap();
        server.await.unwrap().unwrap();
        let config: Value = serde_json::from_slice(&std::fs::read(&paths.config).unwrap()).unwrap();
        assert_eq!(
            config.pointer("/llm/routing/chat/model"),
            Some(&json!("openai/gpt-5-chat"))
        );
        assert_eq!(
            config.pointer("/llm/providers/openrouter/apiKey"),
            Some(&json!("isolated-first-run-key"))
        );
    }
}
