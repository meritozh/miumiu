// gpui-kit facade aliases (mechanical shim — call sites keep gpui:: / gpui_component:: paths).
use gpui_kit as gpui;
use gpui_kit::component as gpui_component;

use gpui::{
    div, prelude::FluentBuilder as _, px, AppContext as _, Context, Entity, IntoElement,
    ParentElement as _, Render, Styled, Subscription, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputContentType, InputState},
    v_flex, ActiveTheme as _, Disableable as _, Selectable as _, StyledExt as _, TitleBar,
};

use crate::daemon::setup::setup_providers;
use crate::llm::codex;
use crate::llm::types::ProviderId;
use crate::memory::paths::RuntimePaths;
use crate::transport::tui::launchboard::{
    default_model_for_provider, detect_computer_use_driver, persist_setup_choices, SetupChoices,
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
    _show_key: bool,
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
            _show_key: false,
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
        if let Err(error) = persist_setup_choices(
            &self.paths,
            &SetupChoices {
                provider,
                api_key,
                base_url,
                model,
                add_cua_mcp: self.add_cua,
                cua_path: self.cua_path.clone(),
            },
        ) {
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        let paths = self.paths.clone();
        window.remove_window();
        super::open_chat_after_setup(paths, cx);
    }

    fn connect_codex(&mut self, cx: &mut Context<Self>) {
        match codex::login() {
            Ok(_) => {
                self.error = None;
                self.step = Step::Model;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        cx.notify();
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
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
                                                Button::new("codex-login")
                                                    .primary()
                                                    .label("Connect Codex…")
                                                    .on_click(cx.listener(|this, _, _, cx| this.connect_codex(cx))),
                                            ),
                                    )
                                } else {
                                    el.child(v_flex().gap_3()
                                        .child(Input::new(&self.api_key).content_type(InputContentType::Password).mask_toggle())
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
                                            .disabled(self.step == Step::Welcome)
                                            .on_click(cx.listener(|this, _, _, cx| this.back(cx))),
                                    )
                                    .child(
                                        Button::new("next")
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
