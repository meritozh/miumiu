use std::sync::Arc;
use std::time::Duration;

use gpui_kit as gpui;
use gpui_kit::component as gpui_component;

use gpui::base::StyledExt as _;
use gpui::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, Context, Entity, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    command::{Command, CommandGroup, CommandItem, CommandState},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    list::ListItem,
    message_scroller::{MessageScroller, MessageScrollerState},
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, Icon, IconName, TitleBar,
};

use super::actions::{
    AbortTurn, CloseCommands, ConfirmArmed, ConfirmFile, ConfirmSlash, Escape, FileNext, FilePrev,
    FocusComposer, FocusSidebarSearch, HistoryNext, HistoryPrev, InspectSelection, Interrupt,
    NewSession, OpenCommands, OpenSessions, QuitApp, SlashNext, SlashPrev, SubmitComposer,
    ToggleDetails, ToggleOperations, ToggleSelection, ToggleSidebar, ToggleThinking,
    TranscriptDown, TranscriptUp,
};
use super::details::{self, PanelSection};
use super::engine::{DesktopCommand, EngineHandle};
use super::snapshot::{ChatSnapshot, ConnectionPhase};
use super::{theme, transcript};

/// Which collapsible right-rail sections are expanded. Local UI state only.
#[derive(Clone, Copy)]
struct PanelOpen {
    tasks: bool,
    tools: bool,
    context: bool,
    memory: bool,
    route: bool,
    activity: bool,
}

impl Default for PanelOpen {
    fn default() -> Self {
        Self {
            tasks: true,
            tools: false,
            context: true,
            memory: false,
            route: true,
            activity: false,
        }
    }
}

impl PanelOpen {
    fn get(self, section: PanelSection) -> bool {
        match section {
            PanelSection::Tasks => self.tasks,
            PanelSection::Tools => self.tools,
            PanelSection::Context => self.context,
            PanelSection::Memory => self.memory,
            PanelSection::Route => self.route,
            PanelSection::Activity => self.activity,
        }
    }

    fn set(&mut self, section: PanelSection, open: bool) {
        match section {
            PanelSection::Tasks => self.tasks = open,
            PanelSection::Tools => self.tools = open,
            PanelSection::Context => self.context = open,
            PanelSection::Memory => self.memory = open,
            PanelSection::Route => self.route = open,
            PanelSection::Activity => self.activity = open,
        }
    }
}

pub struct Workspace {
    engine: EngineHandle,
    snapshot: Arc<ChatSnapshot>,
    composer: Entity<TextareaState>,
    search: Entity<InputState>,
    scroller: Entity<MessageScrollerState>,
    palette: Entity<CommandState>,
    palette_open: bool,
    sidebar_visible: bool,
    panel: PanelOpen,
    last_input_revision: u64,
    last_block_count: usize,
    last_session_id: String,
    /// Last composer text we pushed to the engine via `SetInput`. The local
    /// Textarea owns IME/composition state, so we only `set_value` when the
    /// backend text differs (history nav, slash/file completion, clear) rather
    /// than on our own echo.
    last_sent_input: String,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(engine: EngineHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let snapshot = engine.current_snapshot();
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("给 miumiu 发消息…（Enter 发送，Shift+Enter 换行）")
                .auto_grow(1, 6)
                .submit_on_enter(true)
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索会话…"));
        let scroller = cx.new(|cx| MessageScrollerState::new(snapshot.blocks.len().max(1), cx));
        let palette = cx.new(|cx| CommandState::new(window, cx));
        let focus = cx.focus_handle();

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &composer,
            window,
            |this, state, event, _window, cx| match event {
                InputEvent::Change => {
                    let text = state.read(cx).value().to_string();
                    let cursor = text.chars().count();
                    this.last_sent_input = text.clone();
                    this.engine.send(DesktopCommand::SetInput { text, cursor });
                }
                InputEvent::PressEnter { shift, .. } if !*shift => {
                    this.engine.send(DesktopCommand::Submit);
                }
                _ => {}
            },
        ));
        subscriptions.push(
            cx.subscribe_in(&search, window, |this, state, event, _window, cx| {
                if let InputEvent::Change = event {
                    let text = state.read(cx).value().to_string();
                    this.engine.send(DesktopCommand::SessionQuery(text));
                }
            }),
        );

        let workspace = Self {
            engine: engine.clone(),
            snapshot,
            composer,
            search,
            scroller,
            palette,
            palette_open: false,
            sidebar_visible: true,
            panel: PanelOpen::default(),
            last_input_revision: 0,
            last_block_count: 0,
            last_session_id: String::new(),
            last_sent_input: String::new(),
            focus,
            _subscriptions: subscriptions,
        };

        workspace.spawn_snapshot_pump(window, cx);
        workspace
    }

    fn spawn_snapshot_pump(&self, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(32))
                .await;
            let snap = engine.current_snapshot();
            let quit = this
                .update_in(cx, |this, window, cx| {
                    this.apply_snapshot(snap, window, cx);
                    this.snapshot.should_quit
                })
                .unwrap_or(true);
            if quit {
                let _ = this.update_in(cx, |_, _, cx| cx.quit());
                break;
            }
        })
        .detach();
    }

    fn apply_snapshot(
        &mut self,
        snap: Arc<ChatSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Arc::ptr_eq(&self.snapshot, &snap) {
            return;
        }
        let block_count = snap.blocks.len();
        let session_changed = snap.session_id != self.last_session_id;
        if session_changed {
            // A different conversation: rebuild the list and follow the tail.
            self.scroller
                .update(cx, |state, cx| state.reset(block_count.max(1), cx));
        } else if block_count > self.last_block_count {
            // New blocks appended (user turn, tool call, assistant start).
            // `append` keeps the current scroll anchor: if the user scrolled
            // up we do not yank them back; if they followed the tail, they stay.
            let delta = block_count - self.last_block_count;
            self.scroller.update(cx, |state, cx| {
                state.append(delta, cx);
            });
        } else if block_count < self.last_block_count {
            // Trimmed/cleared within the same session: rebuild.
            self.scroller
                .update(cx, |state, cx| state.reset(block_count.max(1), cx));
        } else if snap.pending {
            // Same block count, streaming growth inside rows: remeasure without
            // disturbing the scroll anchor.
            self.scroller.update(cx, |state, cx| state.remeasure(cx));
        }
        self.last_block_count = block_count;
        self.last_session_id = snap.session_id.clone();

        if snap.input_revision != self.last_input_revision {
            // Only touch the Textarea when the backend changed the text out
            // from under us (history recall, slash/file completion, clear).
            // Our own typed echo has already been recorded in `last_sent_input`,
            // so skipping `set_value` there keeps IME composition intact.
            let incoming = snap.composer_text.clone();
            if incoming != self.last_sent_input {
                self.composer.update(cx, |state, cx| {
                    state.set_value(incoming.clone(), window, cx);
                });
                self.last_sent_input = incoming;
            }
            self.last_input_revision = snap.input_revision;
        }
        self.snapshot = snap;
        cx.notify();
    }

    fn send(&self, command: DesktopCommand) {
        self.engine.send(command);
    }

    fn render_titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        let title = session_title(&snap);
        TitleBar::new().child(
            h_flex()
                .id("titlebar-content")
                .w_full()
                .h_full()
                .items_center()
                .gap_2()
                .pr_3()
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .text_color(theme::accent())
                        .child("miumiu"),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_shrink(1.0)
                        .truncate()
                        .text_sm()
                        .font_medium()
                        .text_color(theme::text())
                        .child(title),
                )
                .when_some(snap.work_summary.clone(), |el, summary| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(summary),
                    )
                })
                .child(div().flex_1())
                .child(icon_tool(
                    "new-session",
                    IconName::Plus,
                    "新建会话",
                    cx.listener(|this, _, _, _| this.send(DesktopCommand::NewSession)),
                ))
                .child(icon_tool(
                    "commands",
                    IconName::Search,
                    "命令面板",
                    cx.listener(|this, _, _, cx| this.toggle_palette(cx)),
                ))
                .child(icon_tool(
                    "toggle-details",
                    IconName::PanelRight,
                    "运行详情",
                    cx.listener(|this, _, _, _| this.send(DesktopCommand::TogglePanel)),
                )),
        )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        let entries = if snap.session_matches.is_empty() {
            snap.session_entries.clone()
        } else {
            snap.session_matches.clone()
        };
        let current = snap.session_id.clone();
        let total = snap.session_entries.len();

        v_flex()
            .size_full()
            .bg(theme::sidebar())
            .child(self.render_connection_strip(cx))
            .child(
                h_flex()
                    .h(px(46.))
                    .px_3()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme::text_muted())
                            .child(format!("当前工作区 · {total} 个会话")),
                    )
                    .child(icon_tool(
                        "sidebar-new",
                        IconName::Plus,
                        "新建会话",
                        cx.listener(|this, _, _, _| this.send(DesktopCommand::NewSession)),
                    )),
            )
            .child(div().px_2().pb_1().child(Input::new(&self.search)))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_2()
                    .pb_3()
                    .gap_0p5()
                    .when(entries.is_empty(), |el| {
                        el.child(
                            div()
                                .px_2()
                                .pt_3()
                                .text_sm()
                                .text_color(theme::text_muted())
                                .child("没有匹配的会话"),
                        )
                    })
                    .children(entries.iter().map(|entry| {
                        let id = entry.id.clone();
                        let active = id == current;
                        let title = if entry.title.is_empty() {
                            short_id(&id)
                        } else {
                            entry.title.clone()
                        };
                        let meta = if entry.live {
                            "进行中".to_string()
                        } else if entry.turn_count > 0 {
                            format!("{} 轮", entry.turn_count)
                        } else {
                            String::new()
                        };
                        v_flex()
                            .id(SharedString::from(format!("session-{id}")))
                            .px_2()
                            .py_1p5()
                            .rounded(px(6.))
                            .gap_0p5()
                            .when(active, |row| row.bg(theme::overlay_strong()))
                            .hover(|row| row.bg(theme::overlay()))
                            .active(|row| row.opacity(0.8))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.send(DesktopCommand::SelectSession(id.clone()));
                                this.send(DesktopCommand::SessionQuery(String::new()));
                                this.search.update(cx, |state, cx| {
                                    state.set_value(String::new(), window, cx);
                                });
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().size(px(6.)).rounded_full().bg(if active {
                                        theme::accent()
                                    } else if entry.live {
                                        theme::live()
                                    } else {
                                        theme::text_ghost()
                                    }))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_sm()
                                            .text_color(if active {
                                                theme::text()
                                            } else {
                                                theme::text_secondary()
                                            })
                                            .child(title),
                                    ),
                            )
                            .when(!meta.is_empty(), |row| {
                                row.child(
                                    div()
                                        .pl(px(12.))
                                        .text_xs()
                                        .text_color(theme::text_ghost())
                                        .child(meta),
                                )
                            })
                    })),
            )
    }

    fn render_connection_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        let (color, label) = match snap.connection.phase {
            ConnectionPhase::Ready => (theme::success(), "已连接".to_string()),
            ConnectionPhase::Starting => (theme::live(), "正在连接…".to_string()),
            ConnectionPhase::Error => (theme::error(), "连接错误".to_string()),
            ConnectionPhase::Disconnected => (theme::warning(), "已断开".to_string()),
        };
        let show_retry = matches!(
            snap.connection.phase,
            ConnectionPhase::Error | ConnectionPhase::Disconnected
        );
        h_flex()
            .gap_2()
            .items_center()
            .px_3()
            .py_1p5()
            .child(div().size(px(7.)).rounded_full().bg(color))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child(if snap.connection.message.is_empty() {
                        label
                    } else {
                        snap.connection.message.clone()
                    }),
            )
            .when(show_retry, |row| {
                row.child(
                    Button::new("retry-connection")
                        .ghost()
                        .compact()
                        .label("重试")
                        .on_click(cx.listener(|this, _, _, _| {
                            this.send(DesktopCommand::RetryConnection);
                        })),
                )
            })
    }

    fn render_right_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        let engine = self.engine.clone();
        v_flex()
            .size_full()
            .min_h_0()
            .overflow_y_scrollbar()
            .px_2()
            .py_2()
            .gap_0p5()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .font_medium()
                    .text_color(theme::text_ghost())
                    .child("运行详情"),
            )
            .children(PanelSection::ALL.iter().map(move |&section| {
                let open = self.panel.get(section);
                let count = section.count(&snap);
                let refresh = section_refresh(section);
                let refreshing = section_refreshing(section, &snap);
                v_flex()
                    .child(
                        h_flex()
                            .id(SharedString::from(format!("section-{}", section.label())))
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(6.))
                            .items_center()
                            .gap_1p5()
                            .hover(|row| row.bg(theme::overlay()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let next = !this.panel.get(section);
                                this.panel.set(section, next);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_ghost())
                                    .child(if open { "▾" } else { "▸" }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_sm()
                                    .font_medium()
                                    .text_color(theme::text_secondary())
                                    .child(section.label()),
                            )
                            .when_some(count, |row, n| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_ghost())
                                        .child(n.to_string()),
                                )
                            })
                            .when_some(refresh, |row, cmd| {
                                row.child(
                                    Button::new(format!("refresh-{}", section.label()))
                                        .ghost()
                                        .compact()
                                        .label("↻")
                                        .tooltip("刷新")
                                        .loading(refreshing)
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.send(cmd.clone());
                                        })),
                                )
                            }),
                    )
                    .when(open, |body| {
                        body.child(
                            div()
                                .px_2()
                                .pb_2()
                                .pt_0p5()
                                .child(details::render_body(section, &snap, &engine, cx)),
                        )
                    })
                    .into_any_element()
            }))
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        let can_send = !snap.composer_text.trim().is_empty() && !snap.pending;
        let model = format!("{}/{}", snap.model_route.provider, snap.model_route.model);

        v_flex()
            .flex_none()
            .px(px(20.))
            .pb(px(16.))
            .pt(px(4.))
            .w_full()
            .child(self.render_completion_popup(cx))
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(theme::CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .rounded(px(13.))
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::composer())
                    .py(px(10.))
                    .child(Textarea::new(&self.composer).appearance(false).h(px(56.)))
                    .child(
                        h_flex()
                            .mt(px(8.))
                            .px(px(10.))
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("model-chip")
                                    .ghost()
                                    .compact()
                                    .label(model)
                                    .tooltip("切换模型")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.snapshot.panel_visible {
                                            this.send(DesktopCommand::TogglePanel);
                                        }
                                        this.panel.route = true;
                                        cx.notify();
                                    })),
                            )
                            .child(div().flex_1())
                            .child(self.render_send_or_stop(can_send, snap.pending, cx)),
                    ),
            )
    }

    fn render_send_or_stop(
        &self,
        can_send: bool,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (fill, glyph, action) = if pending {
            (
                theme::overlay_strong(),
                theme::text(),
                DesktopCommand::Abort,
            )
        } else {
            (
                if can_send {
                    theme::inverse()
                } else {
                    theme::overlay_strong()
                },
                if can_send {
                    theme::on_inverse()
                } else {
                    theme::text_ghost()
                },
                DesktopCommand::Submit,
            )
        };
        div()
            .id("send-or-stop")
            .size(px(26.))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(fill)
            .hover(|el| el.opacity(0.9))
            .active(|el| el.opacity(0.8))
            .child(
                Icon::new(if pending {
                    IconName::Pause
                } else {
                    IconName::ArrowUp
                })
                .text_color(glyph),
            )
            .on_click(cx.listener(move |this, _, _, _| this.send(action.clone())))
    }

    fn render_completion_popup(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        if snap.slash_visible {
            return v_flex()
                .w_full()
                .max_h(px(240.))
                .rounded(px(13.))
                .border_1()
                .border_color(theme::border())
                .bg(theme::raised())
                .p_1()
                .children(snap.slash_matches.iter().enumerate().map(|(ix, entry)| {
                    let selected = ix == snap.slash_selected;
                    ListItem::new(format!("slash-{}", entry.name))
                        .selected(selected)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().font_medium().child(format!("/{}", entry.name)))
                                .child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(entry.description.clone()),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.send(DesktopCommand::ConfirmSlash);
                        }))
                }))
                .into_any_element();
        }
        if snap.file_visible {
            return v_flex()
                .w_full()
                .max_h(px(240.))
                .rounded(px(13.))
                .border_1()
                .border_color(theme::border())
                .bg(theme::raised())
                .p_1()
                .children(snap.file_matches.iter().enumerate().map(|(ix, path)| {
                    let selected = ix == snap.file_selected;
                    ListItem::new(format!("file-{path}"))
                        .selected(selected)
                        .child(path.clone())
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.send(DesktopCommand::ConfirmFile);
                        }))
                }))
                .into_any_element();
        }
        div().into_any_element()
    }

    fn render_palette(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.palette_open {
            return div().into_any_element();
        }
        let skills = self.snapshot.skills.clone();
        div()
            .absolute()
            .inset_0()
            .key_context(super::actions::palette_context())
            .flex()
            .items_start()
            .justify_center()
            .pt_16()
            .bg(cx.theme().background.opacity(0.4))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_palette(cx)),
            )
            .child(
                div()
                    .w(px(520.))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, _| {})
                    .child(
                        Command::new(&self.palette)
                            .placeholder("搜索命令…")
                            .group(
                                CommandGroup::new().label("命令").items(
                                    crate::transport::tui::slash::SlashRegistry::new()
                                        .register_defaults(&skills)
                                        .entries()
                                        .iter()
                                        .filter(|entry| {
                                            matches!(
                                                entry.kind,
                                                crate::transport::tui::slash::SlashEntryKind::Command(
                                                    _
                                                )
                                            )
                                        })
                                        .map(|entry| {
                                            let name = format!("/{}", entry.name);
                                            CommandItem::new()
                                                .label(name.clone())
                                                .keywords([entry.description.clone()])
                                        }),
                                ),
                            )
                            .on_confirm({
                                let this = cx.weak_entity();
                                move |ix, _, cx| {
                                    let _ = this.update(cx, |this, cx| this.confirm_palette(ix, cx));
                                }
                            })
                            .on_cancel({
                                let this = cx.weak_entity();
                                move |_, cx| {
                                    let _ = this.update(cx, |this, cx| this.close_palette(cx));
                                }
                            }),
                    ),
            )
            .into_any_element()
    }

    fn confirm_palette(&mut self, ix: gpui_component::IndexPath, cx: &mut Context<Self>) {
        let skills = self.snapshot.skills.clone();
        let names: Vec<String> = crate::transport::tui::slash::SlashRegistry::new()
            .register_defaults(&skills)
            .entries()
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind,
                    crate::transport::tui::slash::SlashEntryKind::Command(_)
                )
            })
            .map(|entry| format!("/{}", entry.name))
            .collect();
        if let Some(command) = names.get(ix.row).cloned() {
            self.send(DesktopCommand::RunSlash(command));
        }
        self.close_palette(cx);
    }

    fn toggle_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_open = !self.palette_open;
        cx.notify();
    }

    fn close_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_open = false;
        cx.notify();
    }

    fn on_new_session(&mut self, _: &NewSession, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::NewSession);
    }
    fn on_open_sessions(&mut self, _: &OpenSessions, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::OpenSessions);
    }
    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_visible = !self.sidebar_visible;
        cx.notify();
    }
    fn on_toggle_details(&mut self, _: &ToggleDetails, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::TogglePanel);
    }
    fn on_toggle_thinking(&mut self, _: &ToggleThinking, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::ToggleThinking);
    }
    fn on_toggle_operations(
        &mut self,
        _: &ToggleOperations,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.send(DesktopCommand::ToggleOperations);
    }
    fn on_open_commands(&mut self, _: &OpenCommands, _: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        cx.notify();
    }
    fn on_close_commands(&mut self, _: &CloseCommands, _: &mut Window, cx: &mut Context<Self>) {
        self.close_palette(cx);
    }
    fn on_focus_composer(
        &mut self,
        _: &FocusComposer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }
    fn on_focus_sidebar_search(
        &mut self,
        _: &FocusSidebarSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sidebar_visible {
            self.sidebar_visible = true;
            cx.notify();
        }
        self.search.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }
    fn on_abort(&mut self, _: &AbortTurn, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::Abort);
    }
    fn on_submit(&mut self, _: &SubmitComposer, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::Submit);
    }
    fn on_escape(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        if self.palette_open {
            self.close_palette(cx);
            return;
        }
        self.send(DesktopCommand::Escape);
    }
    fn on_interrupt(&mut self, _: &Interrupt, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::Interrupt);
    }
    fn on_confirm_armed(&mut self, _: &ConfirmArmed, _: &mut Window, _: &mut Context<Self>) {
        if self.snapshot.quit_armed || self.snapshot.clear_armed {
            self.send(DesktopCommand::ConfirmArmed);
        }
    }
    fn on_quit(&mut self, _: &QuitApp, _: &mut Window, cx: &mut Context<Self>) {
        self.send(DesktopCommand::Shutdown);
        cx.quit();
    }
    fn on_slash_next(&mut self, _: &SlashNext, _: &mut Window, _: &mut Context<Self>) {
        if self.snapshot.slash_visible {
            self.send(DesktopCommand::SlashNext);
        } else if self.snapshot.file_visible {
            self.send(DesktopCommand::FileNext);
        }
    }
    fn on_slash_prev(&mut self, _: &SlashPrev, _: &mut Window, _: &mut Context<Self>) {
        if self.snapshot.slash_visible {
            self.send(DesktopCommand::SlashPrev);
        } else if self.snapshot.file_visible {
            self.send(DesktopCommand::FilePrev);
        }
    }
    fn on_confirm_slash(&mut self, _: &ConfirmSlash, _: &mut Window, _: &mut Context<Self>) {
        if self.snapshot.slash_visible {
            self.send(DesktopCommand::ConfirmSlash);
        } else if self.snapshot.file_visible {
            self.send(DesktopCommand::ConfirmFile);
        }
    }
    fn on_history_prev(&mut self, _: &HistoryPrev, _: &mut Window, _: &mut Context<Self>) {
        if !self.snapshot.slash_visible && !self.snapshot.file_visible {
            self.send(DesktopCommand::HistoryPrev);
        }
    }
    fn on_history_next(&mut self, _: &HistoryNext, _: &mut Window, _: &mut Context<Self>) {
        if !self.snapshot.slash_visible && !self.snapshot.file_visible {
            self.send(DesktopCommand::HistoryNext);
        }
    }
    fn on_transcript_up(&mut self, _: &TranscriptUp, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::SelectBlock(
            neighbor_block(&self.snapshot, -1).unwrap_or_default(),
        ));
    }
    fn on_transcript_down(&mut self, _: &TranscriptDown, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::SelectBlock(
            neighbor_block(&self.snapshot, 1).unwrap_or_default(),
        ));
    }
    fn on_toggle_selection(&mut self, _: &ToggleSelection, _: &mut Window, _: &mut Context<Self>) {
        if let Some(key) = self.snapshot.selected_block.clone() {
            self.send(DesktopCommand::ToggleBlock(key));
        }
    }
    fn on_inspect(&mut self, _: &InspectSelection, _: &mut Window, _: &mut Context<Self>) {
        if let Some(key) = self.snapshot.selected_block.clone() {
            self.send(DesktopCommand::InspectBlock(key));
        }
    }
    fn on_file_next(&mut self, _: &FileNext, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::FileNext);
    }
    fn on_file_prev(&mut self, _: &FilePrev, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::FilePrev);
    }
    fn on_confirm_file(&mut self, _: &ConfirmFile, _: &mut Window, _: &mut Context<Self>) {
        self.send(DesktopCommand::ConfirmFile);
    }
}

fn neighbor_block(snap: &ChatSnapshot, direction: i8) -> Option<String> {
    if snap.blocks.is_empty() {
        return None;
    }
    let current = snap
        .selected_block
        .as_ref()
        .and_then(|selected| snap.blocks.iter().position(|block| block.key == *selected))
        .unwrap_or(snap.blocks.len() - 1);
    let next = if direction < 0 {
        current.saturating_sub(1)
    } else {
        (current + 1).min(snap.blocks.len() - 1)
    };
    Some(snap.blocks[next].key.clone())
}

fn short_id(id: &str) -> String {
    let compact: String = id.chars().filter(|ch| ch.is_ascii_alphanumeric()).collect();
    if compact.len() <= 8 {
        compact
    } else {
        compact.chars().take(8).collect()
    }
}

fn session_title(snap: &ChatSnapshot) -> String {
    snap.session_entries
        .iter()
        .find(|entry| entry.id == snap.session_id)
        .map(|entry| entry.title.clone())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "新会话".into())
}

fn section_refresh(section: PanelSection) -> Option<DesktopCommand> {
    match section {
        PanelSection::Context => Some(DesktopCommand::RefreshContext),
        PanelSection::Memory => Some(DesktopCommand::RefreshMemory),
        PanelSection::Route => Some(DesktopCommand::RefreshModelRoute),
        _ => None,
    }
}

fn section_refreshing(section: PanelSection, snap: &ChatSnapshot) -> bool {
    match section {
        PanelSection::Context => snap.refresh.context,
        PanelSection::Memory => snap.refresh.memory,
        PanelSection::Route => snap.refresh.route,
        _ => false,
    }
}

fn icon_tool(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    Button::new(id)
        .ghost()
        .icon(icon)
        .tooltip(tooltip)
        .on_click(on_click)
}

fn empty_transcript(snap: &ChatSnapshot) -> impl IntoElement {
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .px_8()
        .pb(px(48.))
        .gap_2()
        .when_some(snap.boot_error.clone(), |el, error| {
            el.child(
                div()
                    .text_sm()
                    .font_medium()
                    .text_color(theme::text())
                    .child(if error.starts_with("Starting") {
                        "正在启动 MiuMiu…"
                    } else {
                        "启动失败"
                    }),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_center()
                    .text_sm()
                    .text_color(theme::text_muted())
                    .child(error),
            )
        })
        .when(snap.boot_error.is_none(), |el| {
            el.child(
                div()
                    .text_sm()
                    .text_color(theme::text_muted())
                    .child("有什么可以帮你的？"),
            )
        })
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.clone();
        let scroller = self.scroller.clone();
        let engine = self.engine.clone();
        let expansion = snap.expansion_overrides.clone();
        let thinking = snap.thinking_visible;
        let all_ops = snap.all_operational_expanded;
        let selected = snap.selected_block.clone();
        let blocks = snap.blocks.clone();

        div()
            .id("app-root")
            .key_context(super::actions::root_context())
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_new_session))
            .on_action(cx.listener(Self::on_open_sessions))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_details))
            .on_action(cx.listener(Self::on_toggle_thinking))
            .on_action(cx.listener(Self::on_toggle_operations))
            .on_action(cx.listener(Self::on_open_commands))
            .on_action(cx.listener(Self::on_close_commands))
            .on_action(cx.listener(Self::on_focus_composer))
            .on_action(cx.listener(Self::on_focus_sidebar_search))
            .on_action(cx.listener(Self::on_abort))
            .on_action(cx.listener(Self::on_submit))
            .on_action(cx.listener(Self::on_escape))
            .on_action(cx.listener(Self::on_interrupt))
            .on_action(cx.listener(Self::on_confirm_armed))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_slash_next))
            .on_action(cx.listener(Self::on_slash_prev))
            .on_action(cx.listener(Self::on_confirm_slash))
            .on_action(cx.listener(Self::on_history_prev))
            .on_action(cx.listener(Self::on_history_next))
            .on_action(cx.listener(Self::on_transcript_up))
            .on_action(cx.listener(Self::on_transcript_down))
            .on_action(cx.listener(Self::on_toggle_selection))
            .on_action(cx.listener(Self::on_inspect))
            .on_action(cx.listener(Self::on_file_next))
            .on_action(cx.listener(Self::on_file_prev))
            .on_action(cx.listener(Self::on_confirm_file))
            .size_full()
            .bg(theme::canvas())
            .text_color(theme::text())
            .flex()
            .flex_col()
            .child(self.render_titlebar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(self.sidebar_visible, |el| {
                        el.child(
                            div()
                                .w(px(theme::SIDEBAR_WIDTH))
                                .h_full()
                                .flex_none()
                                .child(self.render_sidebar(cx)),
                        )
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .bg(theme::surface())
                            .when(self.sidebar_visible, |el| {
                                el.border_r_1().border_color(theme::sidebar_border())
                            })
                            .child(
                                div()
                                    .id("transcript")
                                    .key_context(super::actions::transcript_context())
                                    .flex_1()
                                    .min_h_0()
                                    .when(blocks.is_empty(), |el| el.child(empty_transcript(&snap)))
                                    .when(!blocks.is_empty(), |el| {
                                        el.child(MessageScroller::new(
                                            "transcript-list",
                                            scroller,
                                            {
                                                let blocks = blocks.clone();
                                                let expansion = expansion.clone();
                                                let selected = selected.clone();
                                                let engine = engine.clone();
                                                move |ix, _window, cx| {
                                                    transcript::render_block(
                                                        blocks.get(ix),
                                                        selected.as_deref(),
                                                        expansion.as_ref(),
                                                        all_ops,
                                                        thinking,
                                                        engine.clone(),
                                                        cx,
                                                    )
                                                }
                                            },
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .key_context(super::actions::composer_context())
                                    .child(self.render_composer(cx)),
                            ),
                    )
                    .when(snap.panel_visible, |el| {
                        el.child(
                            div()
                                .w(px(theme::PANEL_WIDTH))
                                .h_full()
                                .border_l_1()
                                .border_color(theme::sidebar_border())
                                .bg(theme::sidebar())
                                .child(self.render_right_panel(cx)),
                        )
                    }),
            )
            .when_some(snap.detail.as_ref(), |el, detail| {
                el.child(details::render_overlay(detail, self.engine.clone(), cx))
            })
            .child(self.render_palette(cx))
    }
}
