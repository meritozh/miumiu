use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputContentType, InputState},
    v_flex, ActiveTheme as _, Disableable as _, Selectable as _, StyledExt as _, TitleBar,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AppContext as _, Context, Entity, IntoElement,
    ParentElement as _, Render, Styled, Subscription, Window,
};

use crate::daemon::protocol::SetupRequest as SetupChoices;
use crate::daemon::setup::setup_providers;
use crate::llm::codex;
use crate::llm::types::ProviderId;
use crate::memory::paths::RuntimePaths;
use crate::transport::setup::{
    default_model_for as default_model_for_provider,
    detect_cua_driver as detect_computer_use_driver,
};

use super::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Welcome,
    Provider,
    ApiKey,
    Model,
    ComputerUse,
    Ready,
}

pub struct SetupView {
    paths: RuntimePaths,
    step: Step,
    provider_ix: usize,
    api_key: Entity<InputState>,
    base_url: Entity<InputState>,
    model: Entity<InputState>,
    add_cua: bool,
    cua_path: Option<std::path::PathBuf>,
    busy: bool,
    job: Option<super::setup_job::SetupJob>,
    _operation: Option<gpui_kit::Task<()>>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SetupView {
    pub fn new(paths: RuntimePaths, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let api_key = cx.new(|cx| InputState::new(window, cx).placeholder("sk-…").masked(true));
        let base_url = cx.new(|cx| InputState::new(window, cx).placeholder("https://…"));
        let model = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(default_model_for_provider(setup_providers()[0]))
        });
        Self {
            paths,
            step: Step::Welcome,
            provider_ix: 0,
            api_key,
            base_url,
            model,
            add_cua: false,
            cua_path: detect_computer_use_driver(),
            busy: false,
            job: None,
            _operation: None,
            error: None,
            _subscriptions: Vec::new(),
        }
    }

    fn provider(&self) -> ProviderId {
        setup_providers()
            .get(self.provider_ix)
            .copied()
            .unwrap_or(setup_providers()[0])
    }

    fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.step = match self.step {
            Step::Welcome => Step::Provider,
            Step::Provider => Step::ApiKey,
            Step::ApiKey
                if self.provider() == ProviderId::Custom
                    && self.base_url.read(cx).value().trim().is_empty() =>
            {
                self.error = Some("Enter the base URL of your Responses API service.".into());
                cx.notify();
                return;
            }
            Step::ApiKey => Step::Model,
            Step::Model => Step::ComputerUse,
            Step::ComputerUse => Step::Ready,
            Step::Ready => {
                self.finish(window, cx);
                return;
            }
        };
        if self.step == Step::Model {
            let default = default_model_for_provider(self.provider());
            self.model.update(cx, |state, cx| {
                if state.value().is_empty() {
                    state.set_value(default, window, cx);
                }
            });
        }
        cx.notify();
    }

    fn back(&mut self, cx: &mut Context<Self>) {
        self.step = match self.step {
            Step::Welcome => Step::Welcome,
            Step::Provider => Step::Welcome,
            Step::ApiKey => Step::Provider,
            Step::Model => Step::ApiKey,
            Step::ComputerUse => Step::Model,
            Step::Ready => Step::ComputerUse,
        };
        cx.notify();
    }

    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provider = self.provider();
        let api_key = self.api_key.read(cx).value().to_string();
        let base_url = self.base_url.read(cx).value().to_string();
        let mut model = self.model.read(cx).value().to_string();
        if model.trim().is_empty() {
            model = default_model_for_provider(provider).to_string();
        }
        if self.busy {
            return;
        }
        let choices = SetupChoices {
            provider,
            api_key,
            base_url,
            model,
            add_cua_mcp: self.add_cua,
            cua_path: self.cua_path.clone(),
        };
        let paths = self.paths.clone();
        self.busy = true;
        cx.notify();
        let started = super::setup_job::SetupJob::start(move |stop| async move {
            tokio::select! {
                _=stop.cancelled()=>anyhow::bail!("Setup cancelled"),
                result=async {
                    let client=crate::daemon::client::DaemonClient::connect_for_setup(&paths).await?;
                    let result=client.apply_setup(&choices).await?;
                    anyhow::ensure!(result.saved,"Setup was not saved");
                    anyhow::ensure!(!result.restart_required,"Configuration saved. Restart the daemon to apply it.");
                    Ok::<_,anyhow::Error>(paths)
                }=>result,
            }
        });
        let (owner, job) = match started {
            Ok(value) => value,
            Err(error) => {
                self.busy = false;
                self.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.job = Some(owner);
        self._operation = Some(cx.spawn_in(window, async move |this, cx| {
            let result = job
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Setup connection closed")));
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.job.take();
                match result {
                    Ok(paths) => {
                        window.remove_window();
                        super::open_chat_after_setup(paths, cx);
                    }
                    Err(error) => {
                        this.error = Some(error.to_string());
                        cx.notify();
                    }
                }
            });
        }));
    }

    fn connect_codex(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let started = super::setup_job::SetupJob::start(|stop| async move {
            let binary = codex::binary()
                .ok_or_else(|| anyhow::anyhow!("Install Codex CLI to connect this provider"))?;
            let mut child = tokio::process::Command::new(binary)
                .arg("login")
                .kill_on_drop(true)
                .spawn()?;
            let status = tokio::select! {
                _=stop.cancelled()=>{child.kill().await?;let _=child.wait().await;anyhow::bail!("Login cancelled");},
                result=child.wait()=>result?,
            };
            anyhow::ensure!(status.success(), "Codex login exited with {status}");
            anyhow::ensure!(
                codex::status().chatgpt_logged_in,
                "Codex login has not completed"
            );
            Ok(())
        });
        let (owner, job) = match started {
            Ok(value) => value,
            Err(error) => {
                self.busy = false;
                self.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.job = Some(owner);
        self._operation = Some(cx.spawn(async move |this, cx| {
            let result = job
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Login connection closed")));
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.job.take();
                match result {
                    Ok(_) => {
                        this.error = None;
                        this.step = Step::Model;
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        }));
    }
}

impl Render for SetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let provider = self.provider();
        let title = match self.step {
            Step::Welcome => "Welcome",
            Step::Provider => "Choose your provider",
            Step::ApiKey => "Authenticate",
            Step::Model => "Choose your model",
            Step::ComputerUse => "Computer use",
            Step::Ready => "You’re all set",
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(TitleBar::new().child(
                div()
                    .pl_2()
                    .font_semibold()
                    .text_color(theme::accent())
                    .child("miumiu setup"),
            ))
            .child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .p_8()
                    .child(
                        v_flex()
                            .w(px(480.))
                            .gap_4()
                            .child(div().text_xl().font_semibold().child(title))
                            .when(self.step == Step::Welcome, |el| {
                                el.child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("A local assistant with a quiet workshop for chat, tools, memory, and workflows."),
                                )
                            })
                            .when(self.step == Step::Provider, |el| {
                                el.child(v_flex().gap_2().children(setup_providers().iter().enumerate().map(|(ix, id)| {
                                    let selected = ix == self.provider_ix;
                                    Button::new(format!("provider-{}", id.as_route_name()))
                                        .w_full()
                                        .label(id.as_route_name())
                                        .selected(selected)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.provider_ix != ix {
                                                for input in [&this.api_key,&this.base_url,&this.model] {
                                                    input.update(cx, |s,cx|s.set_value("",window,cx));
                                                }
                                            }
                                            this.provider_ix = ix;
                                            cx.notify();
                                        }))
                                })))
                            })
                            .when(self.step == Step::ApiKey, |el| {
                                if provider.uses_subscription() {
                                    el.child(
                                        v_flex()
                                            .gap_3()
                                            .child(div().child("Codex uses `codex login` instead of an API key."))
                                            .child(
                                                Button::new("codex-login").disabled(self.busy)
                                                    .primary()
                                                    .label("Connect Codex…")
                                                    .on_click(cx.listener(|this, _, _, cx| this.connect_codex(cx))),
                                            ),
                                    )
                                } else {
                                    el.child(v_flex().gap_3()
                                        .child(Input::new(&self.api_key).content_type(InputContentType::Password).mask_toggle())
                                        .when(provider==ProviderId::Custom, |el|el.child("Responses API base URL"))
                                        .child(Input::new(&self.base_url)))
                                }
                            })
                            .when(self.step == Step::Model, |el| {
                                el.child(Input::new(&self.model))
                            })
                            .when(self.step == Step::ComputerUse, |el| {
                                el.child(
                                    v_flex()
                                        .gap_2()
                                        .child(div().child(if self.cua_path.is_some() {
                                            "cua-driver was found. Add it as an MCP server?"
                                        } else {
                                            "cua-driver was not found. You can skip this."
                                        }))
                                        .child(
                                            Button::new("toggle-cua")
                                                .label(if self.add_cua { "Will add cua-driver" } else { "Skip computer use" })
                                                .selected(self.add_cua)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.add_cua = !this.add_cua;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .when(self.step == Step::Ready, |el| {
                                el.child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "Provider {} · model {}",
                                            provider.as_route_name(),
                                            self.model.read(cx).value()
                                        )),
                                )
                            })
                            .when_some(self.error.clone(), |el, error| {
                                el.child(div().text_color(theme::error()).child(error))
                            })
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(
                                        Button::new("back")
                                            .ghost()
                                            .label("Back")
                                            .disabled(self.busy || self.step == Step::Welcome)
                                            .on_click(cx.listener(|this, _, _, cx| this.back(cx))),
                                    )
                                    .child(
                                        Button::new("next").disabled(self.busy)
                                            .primary()
                                            .label(if self.step == Step::Ready {
                                                "Start chatting"
                                            } else {
                                                "Continue"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| this.next(window, cx))),
                                    ),
                            ),
                    ),
            )
    }
}
