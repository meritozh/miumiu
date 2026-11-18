//! Window-owned chat state. A daemon update never replaces the active native
//! editor. Only the matching receipt may clear precisely the draft it accepted.
use super::{
    actions::{self, Action},
    details::{self, DetailOverlay, Panel},
    engine::{DesktopCommand, EngineHandle},
    snapshot::{ChatSnapshot, PanelQuery, SubmissionState},
    transcript, Section,
};
use crate::{
    daemon::client::ChatSubmission,
    transport::timeline::{TimelineBlock, TimelineBlockKind},
};
use miumiu_ui::{self as ui, chat as widgets};
use nsh_core::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Default)]
struct Draft {
    text: String,
    selection: (u32, u32),
    revision: u64,
    flight: Option<(String, u64, String)>,
}

impl Draft {
    fn restore(state: Option<&SubmissionState>) -> Self {
        match state.filter(|s| !s.accepted && s.retryable) {
            Some(s) => {
                let end = s.canonical.encode_utf16().count() as u32;
                Self {
                    selection: (end, end),
                    text: s.canonical.clone(),
                    revision: s.draft_revision,
                    flight: Some((s.message_id.clone(), s.draft_revision, s.canonical.clone())),
                }
            }
            None => Self::default(),
        }
    }
    fn edit(&mut self, text: &str) {
        if self.text != text {
            self.text = text.to_owned();
            self.revision += 1;
        }
    }
    fn reconcile(&mut self, state: &SubmissionState) {
        let Some((id, revision, text)) = &self.flight else {
            return;
        };
        if id != &state.message_id {
            return;
        }
        if state.accepted && *revision == state.draft_revision {
            if self.revision == *revision && &self.text == text {
                self.text.clear();
                self.selection = (0, 0);
            }
            self.flight = None;
        } else if state.error.is_some() && !state.retryable {
            self.flight = None;
        }
    }
}

#[derive(Clone, Copy)]
struct Chat {
    engine: Stored<EngineHandle>,
    snap: Signal<Arc<ChatSnapshot>>,
    blocks: Signal<Arc<Vec<TimelineBlock>>>,
    section: Signal<Section>,
    session: Signal<String>,
    drafts: Stored<HashMap<String, Draft>>,
    harness: super::harness::SelectionEditor,
    value: Signal<String>,
    awaiting_receipt: Signal<bool>,
    editor: ElementRef,
    search_input: ElementRef,
    sidebar: Signal<bool>,
    search: Signal<String>,
    inspector: Signal<bool>,
    panels: Signal<HashSet<Panel>>,
    memory: Signal<String>,
    palette: Signal<bool>,
    skill: Signal<Option<String>>,
    selected: Signal<Option<String>>,
    detail: Signal<Option<DetailOverlay>>,
    expansion: Signal<HashMap<String, bool>>,
    thinking: Signal<bool>,
    operations: Signal<bool>,
    confirm_clear: Signal<bool>,
    error: Signal<Option<String>>,
}

pub(super) fn chat(engine: EngineHandle, section: Signal<Section>) -> AnyElement {
    let mut updates = engine.snapshots();
    let snapshot = updates.borrow_and_update().clone();
    let draft = Draft::restore(snapshot.submission.as_ref());
    let chat = Chat {
        engine: stored(engine),
        snap: signal_with(snapshot.clone(), SignalEquals::Never),
        blocks: signal_with(snapshot.blocks.clone(), SignalEquals::Never),
        section,
        session: signal(snapshot.session_id.clone()),
        value: signal(draft.text.clone()),
        awaiting_receipt: signal(draft.flight.is_some()),
        harness: super::harness::SelectionEditor::new(),
        drafts: stored(HashMap::from([(snapshot.session_id.clone(), draft)])),
        editor: element_ref(),
        search_input: element_ref(),
        sidebar: signal(true),
        search: signal(String::new()),
        inspector: signal(false),
        panels: signal(HashSet::from([Panel::Tasks])),
        memory: signal(String::new()),
        palette: signal(false),
        skill: signal(None),
        selected: signal(None),
        detail: signal(None),
        expansion: signal(HashMap::new()),
        thinking: signal(false),
        operations: signal(false),
        confirm_clear: signal(false),
        error: signal(None),
    };
    effect(move || {
        actions::install_menu(section.get() == Section::Chat, move |action| {
            chat.act(action)
        })
    });
    spawn(async move {
        while updates.changed().await.is_ok() {
            let next = updates.borrow_and_update().clone();
            batch(|| chat.apply(next));
        }
    });
    effect(move || {
        if section.get() == Section::Chat {
            untracked(|| chat.refresh_open_panels());
        } else {
            chat.editor.blur();
            chat.search_input.blur();
            chat.palette.set(false);
            chat.detail.set(None);
        }
    });
    // Unmount inactive native controls, so they release keyboard focus and
    // leave the accessibility tree. Drafts, selection and the receipt pump
    // belong to the workspace above this conditional region.
    when(
        move || section.get() == Section::Chat,
        move || {
            actions::chat_keys(move |action| chat.act(action));
            chat.render()
        },
    )
    .into_element()
}

impl Chat {
    fn dispatch(self, command: DesktopCommand) -> bool {
        let error = self.engine.with(|engine| engine.send(command)).err();
        let sent = error.is_none();
        self.error.set(error);
        sent
    }
    fn apply(self, next: Arc<ChatSnapshot>) {
        let old = self.snap.get_untracked();
        let switched = old.session_id != next.session_id;
        let refresh = next.connected
            && (!old.connected
                || next.generation != old.generation
                || old.conversation.last().map(|t| (&t.run_id, &t.status))
                    != next.conversation.last().map(|t| (&t.run_id, &t.status)));
        let (value, pending) = self.drafts.with(|drafts| {
            if let Some(rejected) = &next.rejected_message {
                for draft in drafts.values_mut() {
                    if draft
                        .flight
                        .as_ref()
                        .is_some_and(|(id, _, _)| id == rejected)
                    {
                        draft.flight = None;
                    }
                }
            }
            let draft = drafts
                .entry(next.session_id.clone())
                .or_insert_with(|| Draft::restore(next.submission.as_ref()));
            if let Some(state) = &next.submission {
                draft.reconcile(state);
            }
            (draft.text.clone(), draft.flight.is_some())
        });
        self.session.set(next.session_id.clone());
        self.value.set(value);
        self.awaiting_receipt.set(pending);
        if !Arc::ptr_eq(&old.blocks, &next.blocks) {
            self.blocks.set(next.blocks.clone());
        }
        self.snap.set(next);
        if switched {
            self.harness.clear();
            self.selected.set(None);
            self.detail.set(None);
            self.expansion.set(HashMap::new());
            self.confirm_clear.set(false);
            self.error.set(None);
        }
        if refresh {
            self.refresh_open_panels();
        }
    }
    fn edit(self, session: &str, text: &str) {
        if session != self.session.get_untracked() {
            return;
        }
        self.drafts.with(|drafts| {
            if let Some(draft) = drafts.get_mut(session) {
                draft.edit(text);
            }
        });
        self.value.set(text.to_owned());
    }
    fn submit(self) {
        let snap = self.snap.get_untracked();
        if self.section.get_untracked() != Section::Chat
            || !snap.connected
            || snap.session_id.is_empty()
            || snap.pending()
        {
            return;
        }
        let (text, revision, flight) = self.drafts.with(|drafts| {
            let d = &drafts[&snap.session_id];
            (d.text.clone(), d.revision, d.flight.is_some())
        });
        if flight {
            self.error
                .set(Some("上一条消息仍待回执，请先查回。".into()));
            return;
        }
        if text.trim().is_empty() {
            return;
        }
        let mut submission = ChatSubmission::new(text.clone(), text.clone());
        submission.harness = self.harness.selection();
        let id = submission.message_id.clone();
        if self.dispatch(DesktopCommand::Submit {
            session: snap.session_id.clone(),
            generation: snap.generation,
            draft_revision: revision,
            submission,
            skill: self.skill.get_untracked(),
        }) {
            self.drafts.with(|drafts| {
                drafts.get_mut(&snap.session_id).unwrap().flight = Some((id, revision, text))
            });
            self.awaiting_receipt.set(true);
            self.harness.clear();
        }
    }
    fn act(self, action: Action) {
        use Action::*;
        if self.section.get_untracked() != Section::Chat && !action.navigates_to_chat() {
            return;
        }
        let snap = self.snap.get_untracked();
        match action {
            New => {
                self.section.set(Section::Chat);
                self.dispatch(DesktopCommand::NewSession);
            }
            Refresh => {
                self.dispatch(DesktopCommand::Refresh);
            }
            Search => {
                self.section.set(Section::Chat);
                self.sidebar.set(true);
                spawn(async move {
                    next_frame().await;
                    self.search_input.focus();
                });
            }
            Commands => {
                self.section.set(Section::Chat);
                self.palette.set(true);
            }
            Details => {
                self.section.set(Section::Chat);
                self.inspector.update(|v| *v = !*v);
                self.refresh_open_panels();
            }
            Sidebar => self.sidebar.update(|v| *v = !*v),
            Thinking => self.thinking.update(|v| *v = !*v),
            Operations => self.operations.update(|v| *v = !*v),
            Focus => {
                self.section.set(Section::Chat);
                self.editor.focus();
            }
            Abort if self.section.get_untracked() == Section::Chat => {
                if let Some(s) = &snap.submission {
                    self.dispatch(DesktopCommand::Abort {
                        session: snap.session_id.clone(),
                        message_id: s.message_id.clone(),
                    });
                }
            }
            Abort => {}
            Submit => self.submit(),
            Undo => {
                self.dispatch(DesktopCommand::Undo {
                    session: snap.session_id.clone(),
                    generation: snap.generation,
                });
            }
            Clear => {
                self.confirm_clear.set(true);
            }
            Inspect => {
                if let Some(block) = self
                    .selected
                    .get_untracked()
                    .and_then(|key| snap.blocks.iter().find(|b| b.key == key))
                {
                    self.detail.set(Some(DetailOverlay {
                        title: block.summary(),
                        body: details::block_text(block),
                    }));
                }
            }
            Escape => {
                self.confirm_clear.set(false);
                self.detail.set(None);
                self.palette.set(false);
            }
        }
    }
    fn refresh_panel(self, panel: Panel) {
        if panel == Panel::Context {
            self.dispatch(DesktopCommand::LoadPanel(
                PanelQuery::Working,
                String::new(),
            ));
        }
        if let Some(query) = panel.query() {
            let term = if panel == Panel::Memory {
                self.memory.get_untracked().trim().to_owned()
            } else {
                String::new()
            };
            self.dispatch(DesktopCommand::LoadPanel(query, term));
        } else if panel == Panel::Models {
            self.dispatch(DesktopCommand::Refresh);
        }
    }
    fn refresh_open_panels(self) {
        if self.section.get_untracked() != Section::Chat
            || !self.inspector.get_untracked()
            || !self.snap.with_untracked(|s| s.connected)
        {
            return;
        }
        for panel in [Panel::Context, Panel::Memory] {
            if self.panels.with_untracked(|open| open.contains(&panel)) {
                self.refresh_panel(panel);
            }
        }
    }

    fn render(self) -> AnyElement {
        ui::page()
            .child(
                ui::toolbar()
                    .child(ui::button("会话", move || self.act(Action::Sidebar)))
                    .child(dynamic(move || {
                        let s = self.snap.get();
                        let title = s
                            .sessions
                            .iter()
                            .find(|v| v.session_id == s.session_id)
                            .map(|v| v.title.lines().next().unwrap_or_default())
                            .unwrap_or_default();
                        ui::label(title).number_of_lines(1)
                    }))
                    .child(dynamic(move || {
                        ui::muted(self.snap.with(|s| {
                            if s.connected {
                                "已连接"
                            } else if s.error.is_some() {
                                "连接异常"
                            } else {
                                "正在连接…"
                            }
                        }))
                    }))
                    .child(ui::button("详情", move || self.act(Action::Details)))
                    .child(ui::button("命令…", move || self.act(Action::Commands))),
            )
            .child(
                widgets::layout()
                    .child(dynamic(move || {
                        self.sidebar.get().then(|| self.sidebar_view())
                    }))
                    .child(ui::page().child(self.timeline()).child(self.composer()))
                    .child(dynamic(move || {
                        self.inspector.get().then(|| self.inspector_view())
                    })),
            )
            .child(dynamic(move || {
                self.palette
                    .get()
                    .then(|| untracked(|| self.palette_view()))
            }))
            .child(dynamic(move || {
                self.detail
                    .get()
                    .map(|d| widgets::detail(d.title, d.body, move || self.detail.set(None)))
            }))
            .into_element()
    }
    fn sidebar_view(self) -> View {
        ui::sidebar()
            .child(
                ui::row()
                    .child(ui::title("会话"))
                    .child(ui::button("新建", move || self.act(Action::New))),
            )
            .child(
                ui::input("搜索会话")
                    .element_ref(&self.search_input)
                    .value(self.search)
                    .on_change(move |v: &str| self.search.set(v.into())),
            )
            .child(ui::scroller().child(dynamic(move || {
                let query = self.search.get().to_lowercase();
                let snap = self.snap.get();
                let items: Vec<_> = snap
                    .sessions
                    .iter()
                    .filter(|s| {
                        [s.title.as_str(), s.preview.as_str(), s.session_id.as_str()]
                            .iter()
                            .any(|v| v.to_lowercase().contains(&query))
                    })
                    .map(|s| {
                        let id = s.session_id.clone();
                        widgets::session(
                            s.title
                                .lines()
                                .next()
                                .filter(|s| !s.is_empty())
                                .unwrap_or("新会话")
                                .into(),
                            format!(
                                "{} 轮 · {}",
                                s.turn_count,
                                s.preview.lines().next().unwrap_or_default()
                            ),
                            id == snap.session_id,
                            move || {
                                if self.dispatch(DesktopCommand::SelectSession(id.clone())) {
                                    self.search.set(String::new());
                                }
                            },
                        )
                    })
                    .collect();
                ui::column()
                    .child(
                        (items.is_empty() && !query.is_empty())
                            .then(|| ui::muted("未找到匹配会话")),
                    )
                    .child(items)
            })))
    }
    fn timeline(self) -> AnyElement {
        let list_ref = element_ref();
        effect(move || {
            self.session.get();
            spawn(async move {
                next_frame().await;
                list_ref.scroll_to_end(false);
            });
        });
        widgets::timeline(
            move || self.blocks.with(|blocks| blocks.len()),
            move || {
                self.blocks
                    .with(|blocks| blocks.iter().map(|block| block.key.clone()).collect())
            },
            move |at| {
                // A streaming reply updates one recycled cell. An unrelated
                // snapshot should not remount selectable text in older cells.
                let presentation = computed(move || {
                    self.blocks.with(|blocks| {
                        let block = blocks.get(at.index())?;
                        let selected = self.selected.with(|key| key.as_ref() == Some(&block.key));
                        let expanded = self.expansion.with(|overrides| {
                            block.expanded(overrides, self.operations.get(), self.thinking.get())
                        });
                        Some((block.clone(), selected, expanded))
                    })
                });
                dynamic(move || {
                    presentation.with(|row| {
                        let (block, selected, expanded) = row.as_ref()?;
                        let key = block.key.clone();
                        let select = key.clone();
                        let expanded = *expanded;
                        Some(transcript::render(
                            block,
                            *selected,
                            expanded,
                            move || self.selected.set(Some(select.clone())),
                            move || {
                                self.expansion.update(|v| {
                                    v.insert(key.clone(), !expanded);
                                })
                            },
                        ))
                    })
                })
            },
        )
        .element_ref(&list_ref)
        .into_element()
    }
    fn composer(self) -> View {
        let status = dynamic(move || self.composer_status());
        let confirmation = dynamic(move || {
            self.confirm_clear.get().then(|| {
                let snap = self.snap.get_untracked();
                ui::row()
                    .child(ui::label("清空当前会话？已受理的工作仍可在工作面板查看。"))
                    .child(ui::button("清空", move || {
                        self.dispatch(DesktopCommand::Clear {
                            session: snap.session_id.clone(),
                            generation: snap.generation,
                        });
                        self.confirm_clear.set(false);
                    }))
                    .child(ui::button("取消", move || self.confirm_clear.set(false)))
            })
        });
        let editor = dynamic(move || {
            let session = self.session.get();
            let edit = session.clone();
            let range = session.clone();
            let selection = self.drafts.with(|drafts| drafts[&session].selection);
            widgets::composer()
                .element_ref(&self.editor)
                .value(self.value)
                .auto_focus(self.section.get_untracked() == Section::Chat)
                .selected_range(selection)
                .on_change(move |value: &str| self.edit(&edit, value))
                .on_selection_change(move |selection: &Selection| {
                    self.drafts.with(|drafts| {
                        if let Some(draft) = drafts.get_mut(&range) {
                            draft.selection = (selection.start, selection.end);
                        }
                    })
                })
                .on_submit(move |value: &str| {
                    if session == self.session.get_untracked() {
                        self.edit(&session, value);
                        self.submit();
                    }
                })
        });
        let route = computed(move || self.snap.with(|s| s.active_model.clone()));
        let pending = computed(move || self.snap.with(|s| s.pending()));
        let controls = ui::row()
            .child(ui::button("执行器…", move || {
                self.harness.open.update(|v| *v = !*v)
            }))
            .child(dynamic(move || {
                ui::button(
                    route.get().unwrap_or_else(|| "命令…".into()),
                    move || self.act(Action::Commands),
                )
            }))
            .child(dynamic(move || {
                self.skill
                    .get()
                    .map(|skill| ui::button(format!("{skill} ×"), move || self.skill.set(None)))
            }))
            .child(ui::muted("Shift+Enter 换行"))
            .child(dynamic(move || {
                if pending.get() {
                    ui::button("停止", move || self.act(Action::Abort))
                } else {
                    ui::button("发送", move || self.submit()).disabled(move || {
                        !self.snap.with(|s| s.connected && !s.session_id.is_empty())
                            || self.value.with(|v| v.trim().is_empty())
                            || self.awaiting_receipt.get()
                    })
                }
            }));
        widgets::reading_column()
            .child(status)
            .child(confirmation)
            .child(when(self.harness.open, move || {
                self.harness.panel(self.snap, move |operation| {
                    let snap = self.snap.get_untracked();
                    self.dispatch(DesktopCommand::Harness {
                        session: snap.session_id.clone(),
                        generation: snap.generation,
                        operation,
                    });
                })
            }))
            .child(editor)
            .child(controls)
    }
    fn composer_status(self) -> View {
        let snap = self.snap.get();
        let submission = snap.submission.as_ref();
        let error = self
            .error
            .get()
            .or_else(|| submission.and_then(|s| s.error.clone()))
            .or_else(|| snap.error.clone());
        let unreported = error.filter(|err| {
            !snap
                .blocks
                .iter()
                .any(|b| matches!(&b.kind, TimelineBlockKind::TurnError { text } if text == err))
        });
        let reconnect = !snap.connected && snap.error.is_some();
        let retry = submission.is_some_and(|s| s.error.is_some() && s.retryable && !s.running);
        ui::column()
            .child(snap.harness.latest.as_ref().map(|run| {
                let decision = run.decision.as_ref();
                let workspace = decision
                    .and_then(|d| d.workspace.as_ref())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                ui::muted(format!(
                    "{} · {} · {} · {}",
                    run.executor().unwrap_or("尚未选定"),
                    run.status(),
                    workspace,
                    decision.map(|d| d.reason.as_str()).unwrap_or_default()
                ))
            }))
            .child(
                snap.connected
                    .then(|| snap.harness.draft_preview(&snap.conversation))
                    .flatten()
                    .map(ui::muted),
            )
            .child(unreported.map(ui::error))
            .child(reconnect.then(|| ui::button("重新连接", move || self.act(Action::Refresh))))
            .child(retry.then(|| {
                ui::button("重试 / 查回回执", move || {
                    self.dispatch(DesktopCommand::Retry {
                        session: snap.session_id.clone(),
                        generation: snap.generation,
                    });
                })
            }))
    }
    fn inspector_view(self) -> Scroll {
        widgets::inspector().child(ui::column().child(Panel::ALL.map(|panel| {
            ui::column()
                .child(ui::button(panel.title(), move || {
                    let open = self.panels.with_untracked(|v| v.contains(&panel));
                    self.panels.update(|v| {
                        if open {
                            v.remove(&panel);
                        } else {
                            v.insert(panel);
                        }
                    });
                    if !open {
                        self.refresh_panel(panel);
                    }
                }))
                .child(dynamic(move || {
                    self.panels.with(|open| open.contains(&panel)).then(|| {
                        ui::column()
                            .child((panel == Panel::Memory).then(|| {
                                ui::input("输入记忆关键词")
                                    .value(self.memory)
                                    .on_change(move |v: &str| self.memory.set(v.into()))
                                    .on_submit(move |_: &str| self.refresh_panel(panel))
                            }))
                            .child(
                                (panel.query().is_some() || panel == Panel::Models).then(|| {
                                    ui::button("刷新", move || self.refresh_panel(panel))
                                }),
                            )
                            .child(dynamic(move || {
                                details::render_body(
                                    panel,
                                    &self.snap.get(),
                                    move |provider, model| {
                                        self.dispatch(DesktopCommand::Model { provider, model });
                                    },
                                )
                            }))
                    })
                }))
        })))
    }
    fn palette_view(self) -> Modal {
        use widgets::CommandItem;
        let mut commands = Vec::new();
        let mut actions = HashMap::new();
        for action in Action::PALETTE {
            let label = action.label();
            commands.push(CommandItem::new(label, label).group("命令"));
            actions.insert(label.to_owned(), Choice::Action(action));
        }
        let snap = self.snap.get_untracked();
        for model in snap.models.iter().filter(|m| m.selectable) {
            let provider = model.info.provider.as_route_name().to_owned();
            let model = model.info.id.clone();
            let label = format!("{provider}/{model}");
            let key = format!("model:{label}");
            commands.push(CommandItem::new(key.clone(), label).group("模型"));
            actions.insert(key, Choice::Model(provider, model));
        }
        for skill in snap.skills.iter() {
            let invocation = if skill.invocation_name.is_empty() {
                &skill.name
            } else {
                &skill.invocation_name
            };
            let key = format!("skill:{invocation}");
            commands.push(
                CommandItem::new(key.clone(), skill.name.clone())
                    .group("技能")
                    .keywords([skill.description.clone()]),
            );
            actions.insert(key, Choice::Skill(invocation.clone()));
        }
        let close = move || {
            self.palette.set(false);
            self.editor.focus();
        };
        widgets::palette(
            commands,
            move |id| {
                if let Some(choice) = actions.get(id.as_str()) {
                    match choice {
                        Choice::Action(a) => self.act(*a),
                        Choice::Model(p, m) => {
                            self.dispatch(DesktopCommand::Model {
                                provider: p.clone(),
                                model: m.clone(),
                            });
                        }
                        Choice::Skill(s) => self.skill.set(Some(s.clone())),
                    }
                }
                close();
            },
            close,
        )
    }
}
enum Choice {
    Action(Action),
    Model(String, String),
    Skill(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_submission_clears_only_the_exact_accepted_draft() {
        let mut state = SubmissionState {
            message_id: "m1".into(),
            draft_revision: 4,
            canonical: "中文草稿".into(),
            accepted: false,
            retryable: true,
            running: false,
            error: Some("unknown receipt".into()),
        };
        let mut edited = Draft::restore(Some(&state));
        let mut unchanged = Draft::restore(Some(&state));
        let mut later = Draft::restore(Some(&state));
        // Editing back to the original text creates a different draft revision.
        edited.edit("中文草稿二");
        edited.edit("中文草稿");
        state.accepted = true;
        state.error = None;
        edited.reconcile(&state);
        assert_eq!(edited.text, "中文草稿");
        assert!(edited.flight.is_none());
        unchanged.reconcile(&state);
        assert!(unchanged.text.is_empty());
        assert!(unchanged.flight.is_none());
        state.message_id = "m2".into();
        later.reconcile(&state);
        assert_eq!(later.text, "中文草稿");
        assert!(later.flight.is_some());
    }
}
