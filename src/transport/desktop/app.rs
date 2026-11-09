//! Native window state. Only explicit input acknowledgements may clear a draft;
//! remote snapshots never replace the editor or its selection.
use super::{
    actions::*,
    details::{self, DetailOverlay},
    engine::{DesktopCommand, EngineHandle},
    snapshot::ChatSnapshot,
    theme,
    transcript::{self, RowAction},
};
use crate::daemon::client::ChatSubmission;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    command::{Command, CommandGroup, CommandItem, CommandState},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    message_scroller::{MessageScroller, MessageScrollerState},
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, Disableable as _, Selectable as _, StyledExt as _, TitleBar,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, Context, Entity, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled, Subscription, Task, Window,
};
use std::{collections::HashMap, rc::Rc, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Chat,
    Work,
    Notifications,
}

struct Flight {
    id: String,
    revision: u64,
    text: String,
}
struct Draft {
    editor: Entity<TextareaState>,
    revision: u64,
    flight: Option<Flight>,
    _subscription: Subscription,
}
pub struct Workspace {
    engine: EngineHandle,
    work: Entity<super::work::WorkWorkspace>,
    section: Section,
    _work_observer: Subscription,
    _work_events: Subscription,
    snapshot: Arc<ChatSnapshot>,
    drafts: HashMap<String, Draft>,
    scroller: Entity<MessageScrollerState>,
    palette: Entity<CommandState>,
    focus: FocusHandle,
    palette_open: bool,
    sidebar: bool,
    panel: bool,
    panel_open: std::collections::HashSet<details::Panel>,
    sidebar_search: Entity<InputState>,
    memory_search: Entity<InputState>,
    _memory_events: Subscription,
    _search_events: Subscription,
    thinking: bool,
    operations: bool,
    expansion: HashMap<String, bool>,
    selected: Option<String>,
    detail: Option<DetailOverlay>,
    selected_skill: Option<String>,
    error: Option<String>,
    clear_armed: bool,
    _pump: Option<Task<()>>,
}
impl Workspace {
    pub fn new(engine: EngineHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let snapshot = engine.current_snapshot();
        // A reopened window can start with an already populated snapshot.
        // The virtual list must know those rows before any later update arrives.
        let scroller = cx.new(|cx| MessageScrollerState::new(snapshot.blocks.len(), cx));
        let work = cx.new(|cx| super::work::WorkWorkspace::new(engine.work(), window, cx));
        let work_observer = cx.observe(&work, |_, _, cx| cx.notify());
        let work_events = cx.subscribe(&work, |this, _, _: &super::work::WorkViewEvent, cx| {
            this.section = Section::Work;
            cx.notify();
        });
        let sidebar_search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索会话"));
        let search_events = cx.subscribe(&sidebar_search, |_, _, _: &InputEvent, cx| cx.notify());
        let memory_search = cx.new(|cx| InputState::new(window, cx).placeholder("输入记忆关键词"));
        let memory_events = cx.subscribe(&memory_search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.refresh_panel(details::Panel::Memory, cx);
            }
            cx.notify();
        });
        let mut this = Self {
            engine: engine.clone(),
            work,
            section: Section::Chat,
            _work_observer: work_observer,
            _work_events: work_events,
            snapshot,
            drafts: HashMap::new(),
            scroller,
            palette: cx.new(|cx| CommandState::new(window, cx)),
            focus: cx.focus_handle(),
            palette_open: false,
            sidebar: true,
            panel: false,
            panel_open: [details::Panel::Tasks].into_iter().collect(),
            sidebar_search,
            memory_search,
            _memory_events: memory_events,
            _search_events: search_events,
            thinking: false,
            operations: false,
            expansion: HashMap::new(),
            selected: None,
            detail: None,
            selected_skill: None,
            error: None,
            clear_armed: false,
            _pump: None,
        };
        this.ensure_draft(window, cx);
        this.focus_editor(window, cx);
        let mut updates = engine.snapshots();
        this._pump = Some(cx.spawn_in(window, async move |this, cx| {
            while updates.changed().await.is_ok() {
                let snapshot = updates.borrow_and_update().clone();
                if this
                    .update_in(cx, |this, window, cx| this.apply(snapshot, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
        this
    }
    fn navigate(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.section = section;
        self.palette_open = false;
        self.detail = None;
        self.work.update(cx, |work, cx| {
            if section == Section::Chat {
                work.hide(cx);
            } else {
                work.show(section == Section::Notifications, window, cx);
            }
        });
        if section == Section::Chat {
            self.focus_editor(window, cx);
            self.refresh_open_panels(cx);
        }
        cx.notify();
    }
    fn navigation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let unread = self.work.read(cx).unread();
        h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .children(
                [
                    (Section::Chat, "聊天".to_owned()),
                    (Section::Work, "工作".to_owned()),
                    (
                        Section::Notifications,
                        if unread > 0 {
                            format!("通知 · {unread}")
                        } else {
                            "通知".into()
                        },
                    ),
                ]
                .into_iter()
                .map(|(section, label)| {
                    Button::new(match section {
                        Section::Chat => "section-chat",
                        Section::Work => "section-work",
                        Section::Notifications => "section-notifications",
                    })
                    .ghost()
                    .label(label)
                    .selected(self.section == section)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.navigate(section, window, cx)),
                    )
                }),
            )
    }
    fn ensure_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.snapshot.session_id.clone();
        if self.drafts.contains_key(&session) {
            return;
        }
        let restore = self
            .snapshot
            .submission
            .as_ref()
            .filter(|s| !s.accepted && s.retryable)
            .cloned();
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("给 MiuMiu 发消息")
                .auto_grow(1, 8)
                .submit_on_enter(true)
        });
        if let Some(state) = &restore {
            editor.update(cx, |e, cx| e.set_value(state.canonical.clone(), window, cx));
        }
        let target = session.clone();
        let subscription =
            cx.subscribe_in(
                &editor,
                window,
                move |this, _, event, window, cx| match event {
                    InputEvent::Change => {
                        if let Some(draft) = this.drafts.get_mut(&target) {
                            draft.revision += 1;
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { shift, .. } if !*shift => {
                        if this.snapshot.session_id == target {
                            this.submit(window, cx);
                        }
                    }
                    _ => {}
                },
            );
        self.drafts.insert(
            session,
            Draft {
                editor,
                revision: restore.as_ref().map_or(0, |s| s.draft_revision),
                flight: restore.map(|s| Flight {
                    id: s.message_id,
                    revision: s.draft_revision,
                    text: s.canonical,
                }),
                _subscription: subscription,
            },
        );
    }
    fn apply(&mut self, snapshot: Arc<ChatSnapshot>, window: &mut Window, cx: &mut Context<Self>) {
        if snapshot.revision <= self.snapshot.revision {
            return;
        }
        let switched = self.snapshot.session_id != snapshot.session_id;
        let count = snapshot.blocks.len();
        if let Some(rejected) = &snapshot.rejected_message {
            for draft in self.drafts.values_mut() {
                if draft.flight.as_ref().is_some_and(|f| &f.id == rejected) {
                    draft.flight = None;
                }
            }
        }
        if let Some(state) = &snapshot.submission {
            if state.error.is_some() && !state.retryable {
                if let Some(draft) = self.drafts.get_mut(&snapshot.session_id) {
                    if draft
                        .flight
                        .as_ref()
                        .is_some_and(|f| f.id == state.message_id)
                    {
                        draft.flight = None;
                    }
                }
            }
            if state.accepted {
                if let Some(draft) = self.drafts.get_mut(&snapshot.session_id) {
                    if let Some(flight) = &draft.flight {
                        if flight.id == state.message_id && flight.revision == state.draft_revision
                        {
                            if draft.revision == flight.revision
                                && draft.editor.read(cx).value().as_str() == flight.text
                            {
                                draft
                                    .editor
                                    .update(cx, |editor, cx| editor.set_value("", window, cx));
                            }
                            draft.flight = None;
                        }
                    }
                }
            }
        }
        let old_count = self.snapshot.blocks.len();
        let refresh = snapshot.connected
            && (!self.snapshot.connected || snapshot.generation != self.snapshot.generation);
        let changed_turn = snapshot.conversation.last().map(|t| (&t.run_id, &t.status))
            != self
                .snapshot
                .conversation
                .last()
                .map(|t| (&t.run_id, &t.status));
        self.snapshot = snapshot;
        if refresh || changed_turn {
            self.refresh_open_panels(cx);
        }
        self.ensure_draft(window, cx);
        self.scroller.update(cx, |state, cx| {
            if switched || old_count != count {
                state.reset(count, cx);
            } else {
                state.remeasure(cx);
            }
        });
        if switched {
            self.selected = None;
            self.detail = None;
            self.clear_armed = false;
            self.focus_editor(window, cx);
        }
        cx.notify();
    }
    fn dispatch(&mut self, command: DesktopCommand, cx: &mut Context<Self>) -> bool {
        match self.engine.send(command) {
            Ok(()) => {
                self.error = None;
                cx.notify();
                true
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                false
            }
        }
    }
    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.section != Section::Chat
            || self.snapshot.session_id.is_empty()
            || !self.snapshot.connected
            || self.snapshot.pending()
        {
            return;
        }
        let draft = &self.drafts[&self.snapshot.session_id];
        if draft.flight.is_some() {
            self.error =
                Some("The previous submission needs a receipt. Use Retry to check it.".into());
            cx.notify();
            return;
        }
        let text = draft.editor.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let revision = draft.revision;
        let submission = ChatSubmission::new(text.clone(), text.clone());
        let id = submission.message_id.clone();
        let command = DesktopCommand::Submit {
            session: self.snapshot.session_id.clone(),
            generation: self.snapshot.generation,
            draft_revision: revision,
            submission,
            skill: self.selected_skill.clone(),
        };
        if self.dispatch(command, cx) {
            self.drafts
                .get_mut(&self.snapshot.session_id)
                .unwrap()
                .flight = Some(Flight { id, revision, text });
        }
    }
    fn abort(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = &self.snapshot.submission {
            self.dispatch(
                DesktopCommand::Abort {
                    session: self.snapshot.session_id.clone(),
                    message_id: state.message_id.clone(),
                },
                cx,
            );
        }
    }
    fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.section != Section::Chat {
            return;
        }
        self.drafts[&self.snapshot.session_id]
            .editor
            .update(cx, |e, cx| e.focus(window, cx));
    }
    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.focus_editor(window, cx);
        cx.notify();
    }
    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.palette.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }
    fn clear(&mut self, cx: &mut Context<Self>) {
        if self.clear_armed {
            self.dispatch(
                DesktopCommand::Clear {
                    session: self.snapshot.session_id.clone(),
                    generation: self.snapshot.generation,
                },
                cx,
            );
            self.clear_armed = false;
        } else {
            self.clear_armed = true;
            cx.notify();
        }
    }
    fn row_action(&mut self, action: RowAction, cx: &mut Context<Self>) {
        match action {
            RowAction::Select(key) => self.selected = Some(key),
            RowAction::Toggle(key) => {
                if let Some(block) = self.snapshot.blocks.iter().find(|b| b.key == key) {
                    let expanded = block.expanded(&self.expansion, self.operations, self.thinking);
                    self.expansion.insert(key, !expanded);
                }
            }
        }
        self.scroller.update(cx, |s, cx| s.remeasure(cx));
        cx.notify();
    }
    fn inspect(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = &self.selected {
            if let Some(block) = self.snapshot.blocks.iter().find(|b| &b.key == key) {
                self.detail = Some(DetailOverlay {
                    title: block.summary(),
                    body: details::block_text(block),
                });
            }
        }
        cx.notify();
    }
    fn toggle_details(&mut self, cx: &mut Context<Self>) {
        self.panel = !self.panel;
        self.refresh_open_panels(cx);
        cx.notify();
    }
    fn refresh_open_panels(&mut self, cx: &mut Context<Self>) {
        if self.panel && self.section == Section::Chat && self.snapshot.connected {
            for panel in [details::Panel::Context, details::Panel::Memory] {
                if self.panel_open.contains(&panel) {
                    self.refresh_panel(panel, cx);
                }
            }
        }
    }
    fn refresh_panel(&mut self, panel: details::Panel, cx: &mut Context<Self>) {
        if panel == details::Panel::Context {
            self.dispatch(
                DesktopCommand::LoadPanel(super::snapshot::PanelQuery::Working, String::new()),
                cx,
            );
        }
        if let Some(query) = panel.query() {
            let text = if panel == details::Panel::Memory {
                self.memory_search.read(cx).value().trim().to_owned()
            } else {
                String::new()
            };
            self.dispatch(DesktopCommand::LoadPanel(query, text), cx);
        } else if panel == details::Panel::Models {
            self.dispatch(DesktopCommand::Refresh, cx);
        }
    }
    fn inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        let select: details::RouteSelection = Rc::new(move |provider, model, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.dispatch(DesktopCommand::Model { provider, model }, cx)
            });
        });
        v_flex()
            .id("runtime-inspector")
            .size_full()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_3()
            .gap_2()
            .children(details::Panel::ALL.into_iter().map(|panel| {
                let open = self.panel_open.contains(&panel);
                v_flex()
                    .gap_2()
                    .pb_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(format!("panel-{}", panel.title()))
                                    .ghost()
                                    .compact()
                                    .label(format!(
                                        "{} {}",
                                        if open { "▾" } else { "▸" },
                                        panel.title()
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.panel_open.remove(&panel) {
                                            this.panel_open.insert(panel);
                                            this.refresh_panel(panel, cx);
                                        }
                                        cx.notify()
                                    })),
                            )
                            .when(
                                open && (panel.query().is_some()
                                    || panel == details::Panel::Models),
                                |el| {
                                    el.child(
                                        Button::new(format!("refresh-{}", panel.title()))
                                            .ghost()
                                            .compact()
                                            .label("刷新")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.refresh_panel(panel, cx);
                                            })),
                                    )
                                },
                            ),
                    )
                    .when(open && panel == details::Panel::Memory, |el| {
                        el.child(Input::new(&self.memory_search))
                    })
                    .when(open, |el| {
                        el.child(details::render_body(
                            panel,
                            &self.snapshot,
                            select.clone(),
                            cx,
                        ))
                    })
            }))
    }
    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.sidebar_search.read(cx).value().to_lowercase();
        let sessions = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| {
                query.is_empty()
                    || s.title.to_lowercase().contains(&query)
                    || s.preview.to_lowercase().contains(&query)
                    || s.session_id.to_lowercase().contains(&query)
            })
            .collect::<Vec<_>>();
        v_flex()
            .w(px(224.))
            .h_full()
            .flex_none()
            .bg(theme::sidebar())
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .p_3()
                    .justify_between()
                    .child(div().font_medium().child("会话"))
                    .child(
                        Button::new("new-session")
                            .ghost()
                            .label("新建")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dispatch(DesktopCommand::NewSession, cx);
                            })),
                    ),
            )
            .child(div().mx_2().mb_2().child(Input::new(&self.sidebar_search)))
            .when(sessions.is_empty() && !query.is_empty(), |el| {
                el.child(div().p_2().text_xs().child("未找到匹配会话"))
            })
            .child(
                v_flex()
                    .id("sessions")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_2()
                    .gap_1()
                    .children(sessions.into_iter().map(|session| {
                        let id = session.session_id.clone();
                        let selected = id == self.snapshot.session_id;
                        let title = if session.title.is_empty() {
                            "新会话".to_owned()
                        } else {
                            session.title.lines().next().unwrap_or_default().to_owned()
                        };
                        v_flex()
                            .id(format!("session-{id}"))
                            .w_full()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .when(selected, |el| el.bg(cx.theme().secondary))
                            .hover(|el| el.bg(theme::overlay()))
                            .child(div().w_full().truncate().text_sm().child(title))
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{} 轮 · {}",
                                        session.turn_count,
                                        session.preview.lines().next().unwrap_or_default()
                                    )),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.dispatch(DesktopCommand::SelectSession(id.clone()), cx) {
                                    this.sidebar_search
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                }
                            }))
                    })),
            )
    }
    fn composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let draft = &self.drafts[&self.snapshot.session_id];
        let pending = self.snapshot.pending();
        let error = self
            .error
            .clone()
            .or_else(|| {
                self.snapshot
                    .submission
                    .as_ref()
                    .and_then(|s| s.error.clone())
            })
            .or_else(|| self.snapshot.error.clone())
            .filter(|error| !self.snapshot.blocks.iter().any(|b| matches!(&b.kind, crate::transport::timeline::TimelineBlockKind::TurnError { text } if text == error)));
        v_flex()
            .w_full()
            .max_w(px(theme::CONTENT_MAX_WIDTH))
            .mx_auto()
            .p_4()
            .gap_2()
            .when_some(error, |el, error| {
                el.child(div().text_sm().text_color(theme::error()).child(error))
            })
            .when(
                self.snapshot
                    .submission
                    .as_ref()
                    .is_some_and(|s| s.error.is_some() && s.retryable && !s.running),
                |el| {
                    el.child(
                        Button::new("retry-message")
                            .label("重试 / 查回回执")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dispatch(
                                    DesktopCommand::Retry {
                                        session: this.snapshot.session_id.clone(),
                                        generation: this.snapshot.generation,
                                    },
                                    cx,
                                );
                            })),
                    )
                },
            )
            .when(self.clear_armed, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .child("清空当前会话？已受理的工作仍可在工作面板查看。"),
                        )
                        .child(
                            Button::new("confirm-clear")
                                .label("清空")
                                .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                        )
                        .child(Button::new("cancel-clear").ghost().label("取消").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.clear_armed = false;
                                cx.notify();
                            }),
                        )),
                )
            })
            .child(Textarea::new(&draft.editor).aria_label("给 MiuMiu 发消息"))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("composer-options")
                            .ghost()
                            .label(
                                self.snapshot
                                    .active_model
                                    .clone()
                                    .unwrap_or_else(|| "命令…".into()),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_palette(window, cx)),
                            ),
                    )
                    .when_some(self.selected_skill.clone(), |el, skill| {
                        el.child(
                            Button::new("clear-skill")
                                .ghost()
                                .label(format!("{skill} ×"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected_skill = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Shift+Enter 换行"),
                    )
                    .child(
                        Button::new("send-message")
                            .primary()
                            .label(if pending { "停止" } else { "发送" })
                            .disabled(
                                !pending
                                    && (!self.snapshot.connected
                                        || draft.editor.read(cx).value().trim().is_empty()
                                        || draft.flight.is_some()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if pending {
                                    this.abort(cx)
                                } else {
                                    this.submit(window, cx)
                                }
                            })),
                    ),
            )
    }
    fn palette(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let commands = [
            "新会话",
            "刷新连接",
            "撤销上一轮",
            "清空会话…",
            "运行详情",
            "显示或隐藏思考",
            "展开或折叠操作",
        ];
        div()
            .absolute()
            .inset_0()
            .key_context(super::actions::palette_context())
            .bg(cx.theme().background.opacity(0.6))
            .flex()
            .justify_center()
            .items_start()
            .pt_16()
            .child(
                div().w(px(560.)).child(
                    Command::new(&self.palette)
                        .placeholder("搜索命令、模型和技能…")
                        .group(
                            CommandGroup::new()
                                .label("命令")
                                .items(commands.into_iter().map(|s| CommandItem::new().label(s))),
                        )
                        .group(
                            CommandGroup::new().label("模型").items(
                                self.snapshot
                                    .models
                                    .iter()
                                    .filter(|m| m.selectable)
                                    .map(|m| {
                                        CommandItem::new()
                                            .label(format!("{}/{}", m.info.provider, m.info.id))
                                    }),
                            ),
                        )
                        .group(CommandGroup::new().label("技能").items(
                            self.snapshot.skills.iter().map(|s| {
                                CommandItem::new()
                                    .label(s.name.clone())
                                    .keywords([s.description.clone()])
                            }),
                        ))
                        .on_confirm({
                            let this = cx.weak_entity();
                            move |ix, window, cx| {
                                let _ = this.update(cx, |this, cx| {
                                    match ix.section {
                                        0 => match ix.row {
                                            0 => {
                                                this.dispatch(DesktopCommand::NewSession, cx);
                                            }
                                            1 => {
                                                this.dispatch(DesktopCommand::Refresh, cx);
                                            }
                                            2 => {
                                                this.dispatch(
                                                    DesktopCommand::Undo {
                                                        session: this.snapshot.session_id.clone(),
                                                        generation: this.snapshot.generation,
                                                    },
                                                    cx,
                                                );
                                            }
                                            3 => this.clear(cx),
                                            4 => this.toggle_details(cx),
                                            5 => this.thinking = !this.thinking,
                                            6 => this.operations = !this.operations,
                                            _ => {}
                                        },
                                        1 => {
                                            if let Some(model) = this
                                                .snapshot
                                                .models
                                                .iter()
                                                .filter(|m| m.selectable)
                                                .nth(ix.row)
                                            {
                                                this.dispatch(
                                                    DesktopCommand::Model {
                                                        provider: model
                                                            .info
                                                            .provider
                                                            .as_route_name()
                                                            .into(),
                                                        model: model.info.id.clone(),
                                                    },
                                                    cx,
                                                );
                                            }
                                        }
                                        2 => {
                                            if let Some(skill) = this.snapshot.skills.get(ix.row) {
                                                this.selected_skill =
                                                    Some(if skill.invocation_name.is_empty() {
                                                        skill.name.clone()
                                                    } else {
                                                        skill.invocation_name.clone()
                                                    });
                                            }
                                        }
                                        _ => {}
                                    }
                                    this.close_palette(window, cx);
                                });
                            }
                        })
                        .on_cancel({
                            let this = cx.weak_entity();
                            move |window, cx| {
                                let _ = this.update(cx, |this, cx| this.close_palette(window, cx));
                            }
                        }),
                ),
            )
    }
}
impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let blocks = self.snapshot.blocks.clone();
        let expansion = self.expansion.clone();
        let selected = self.selected.clone();
        let thinking = self.thinking;
        let operations = self.operations;
        let weak = cx.weak_entity();
        let callback: transcript::RowCallback = Rc::new(move |action, _, cx| {
            let _ = weak.update(cx, |this, cx| this.row_action(action, cx));
        });
        let title = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.session_id == self.snapshot.session_id)
            .map(|s| s.title.lines().next().unwrap_or_default().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "新会话".into());
        div().id("miumiu-workspace").key_context(super::actions::root_context()).track_focus(&self.focus).size_full().bg(cx.theme().background).text_color(cx.theme().foreground)
            .on_action(cx.listener(|this,_:&NewSession,w,cx|{this.navigate(Section::Chat,w,cx);this.dispatch(DesktopCommand::NewSession,cx);}))
            .on_action(cx.listener(|this,_:&OpenSessions,_,cx|{this.sidebar=true;cx.notify();}))
            .on_action(cx.listener(|this,_:&OpenCommands,w,cx|this.open_palette(w,cx)))
            .on_action(cx.listener(|this,_:&CloseCommands,w,cx|this.close_palette(w,cx)))
            .on_action(cx.listener(|this,_:&FocusSidebarSearch,w,cx|{
                this.navigate(Section::Chat,w,cx); this.sidebar=true;
                this.sidebar_search.read(cx).focus_handle(cx).focus(w,cx);cx.notify();
            }))
            .on_action(cx.listener(|this,_:&ToggleSidebar,_,cx|{this.sidebar=!this.sidebar;cx.notify();}))
            .on_action(cx.listener(|this,_:&ToggleDetails,_,cx|{this.toggle_details(cx);}))
            .on_action(cx.listener(|this,_:&ToggleThinking,_,cx|{this.thinking=!this.thinking;cx.notify();}))
            .on_action(cx.listener(|this,_:&ToggleOperations,_,cx|{this.operations=!this.operations;cx.notify();}))
            .on_action(cx.listener(|this,_:&FocusComposer,w,cx|this.focus_editor(w,cx)))
            .on_action(cx.listener(|this,_:&SubmitComposer,w,cx|this.submit(w,cx)))
            .on_action(cx.listener(|this,_:&AbortTurn,_,cx|this.abort(cx)))
            .on_action(cx.listener(|this,_:&Escape,w,cx|{this.detail=None;this.clear_armed=false;this.close_palette(w,cx);}))
            .on_action(cx.listener(|this,_:&InspectSelection,_,cx|this.inspect(cx)))
            .child(v_flex().size_full()
                .child(TitleBar::new().child(h_flex().w_full().items_center().gap_3().px_2().child(div().font_medium().child("miumiu")).child(div().flex_1().min_w_0().truncate().child(title)).child(div().flex_shrink_0().text_xs().text_color(cx.theme().muted_foreground).child(if self.snapshot.connected{"已连接"}else if self.snapshot.error.is_some(){"连接异常"}else{"正在连接…"})).child(Button::new("show-runtime-details").ghost().label("详情").on_click(cx.listener(|this,_,_,cx|{this.toggle_details(cx);})))
                    .child(Button::new("commands").ghost().label("命令…").on_click(cx.listener(|this,_,w,cx|this.open_palette(w,cx))))))
                .child(self.navigation(cx))
                .when(!self.snapshot.connected && self.snapshot.error.is_some(),|el|el.child(h_flex().px_3().gap_2().child(div().text_sm().child(self.snapshot.error.clone().unwrap_or_default())).child(Button::new("retry-connection").ghost().compact().label("重新连接").on_click(cx.listener(|this,_,_,cx|{this.dispatch(DesktopCommand::Refresh,cx);})))) )
                .when(self.section != Section::Chat, |el| el.child(div().flex_1().min_h_0().child(self.work.clone())))
                .when(self.section == Section::Chat, |el| el.child(h_flex().flex_1().min_h_0().when(self.sidebar,|el|el.child(self.sidebar(cx)))
                    .child(v_flex().flex_1().min_w_0().h_full()
                        .child(div().id("conversation").key_context(super::actions::transcript_context()).flex_1().min_h_0().w_full()
                            .when(blocks.is_empty(),|el|el.child(div().p_8().text_color(cx.theme().muted_foreground).child("可以开始聊天，也可以交办一项工作。")))
                            .when(!blocks.is_empty(),|el|el.child(MessageScroller::new("chat-timeline",self.scroller.clone(),move|ix,_,cx|transcript::render_block(blocks.get(ix),selected.as_deref(),&expansion,operations,thinking,callback.clone(),cx)).size_full())))
                        .child(self.composer(cx)))
                    .when(self.panel,|el|el.child(div().w(px(288.)).h_full().border_l_1().border_color(cx.theme().border).child(self.inspector(cx)))))))
            .when(self.palette_open,|el|el.child(self.palette(cx)))
            .when_some(self.detail.as_ref(),|el,detail|el.child(details::render_overlay(detail,cx.listener(|this,_,_,cx|{this.detail=None;cx.notify();}),cx)))
    }
}
