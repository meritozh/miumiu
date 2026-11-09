//! Native selection, drafts and review ownership. Remote projections may change,
//! but only explicit navigation replaces the version a person is reviewing.
use super::{
    client::{WorkCommand, WorkHandle},
    form::{FormEvent, FormMode, WorkForm},
    labels,
    list::{Row, Target, WorkList},
    outbox::Submission,
    state::{RecordKind, WorkClientState},
};
use crate::work::*;
use gpui_kit::component::{
    button::ButtonVariant, input::TextareaState, list::ListState, notification::Notification,
    WindowExt as _,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    ParentElement as _, Subscription, Task, Window,
};
use miumiu_core::WorkId;
use mmdb::{context::RecordPin, native_memory::OperationId};
use std::{collections::HashMap, path::PathBuf, sync::Arc};

pub(crate) enum WorkViewEvent {
    Reveal,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Screen {
    Work,
    Notifications,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Overview,
    Delivery,
    Records,
}
struct PendingForm {
    detail: Arc<WorkDetail>,
    reopen: bool,
}

pub(crate) struct WorkWorkspace {
    pub(super) handle: WorkHandle,
    pub(super) state: Arc<WorkClientState>,
    pub(super) seen: Option<Arc<WorkDetail>>,
    pub(super) delivery: Option<Delivery>,
    pub(super) attention: Option<Attention>,
    pub(super) body_pin: Option<RecordPin>,
    pub(super) body_title: String,
    pub(super) tab: Tab,
    pub(super) screen: Screen,
    pub(super) visible: bool,
    pub(super) list: Entity<ListState<WorkList>>,
    pub(super) notices: Entity<ListState<WorkList>>,
    pub(super) drafts: HashMap<WorkId, Entity<TextareaState>>,
    pub(super) form: Option<Entity<WorkForm>>,
    pub(super) form_visible: bool,
    pub(super) error: Option<String>,
    pub(super) technical: bool,
    pub(super) history_kind: RecordKind,
    pub(super) narrow_detail: bool,
    focus: FocusHandle,
    pending_notice: Option<(WorkNotification, WorkStoreBinding)>,
    pending_form: Option<PendingForm>,
    flights: HashMap<String, OperationId>,
    last_toast: u64,
    _form_events: Option<Subscription>,
    _activation: Subscription,
    _pump: Task<()>,
}
impl EventEmitter<WorkViewEvent> for WorkWorkspace {}
impl WorkWorkspace {
    pub(in crate::transport::desktop) fn new(
        handle: WorkHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = handle.current();
        let weak = cx.weak_entity();
        let list =
            cx.new(|cx| ListState::new(WorkList::new(weak.clone()), window, cx).searchable(false));
        let notices =
            cx.new(|cx| ListState::new(WorkList::new(weak), window, cx).searchable(false));
        let mut updates = handle.snapshots();
        let pump = cx.spawn_in(window, async move |this, cx| {
            while updates.changed().await.is_ok() {
                let state = updates.borrow_and_update().clone();
                if this
                    .update_in(cx, |this, window, cx| this.apply(state, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.visible {
                this.send(WorkCommand::Refresh, cx);
            }
        });
        Self {
            handle,
            state,
            seen: None,
            delivery: None,
            attention: None,
            body_pin: None,
            body_title: String::new(),
            tab: Tab::Overview,
            screen: Screen::Work,
            visible: false,
            list,
            notices,
            drafts: HashMap::new(),
            form: None,
            form_visible: false,
            error: None,
            technical: false,
            history_kind: RecordKind::Events,
            narrow_detail: false,
            focus: cx.focus_handle(),
            pending_notice: None,
            pending_form: None,
            flights: HashMap::new(),
            last_toast: 0,
            _form_events: None,
            _activation: activation,
            _pump: pump,
        }
    }
    pub(in crate::transport::desktop) fn unread(&self) -> u64 {
        self.state
            .notifications
            .as_ref()
            .map_or(0, |n| n.unread_count)
    }
    pub(in crate::transport::desktop) fn show(
        &mut self,
        notifications: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.visible = true;
        self.screen = if notifications {
            Screen::Notifications
        } else {
            Screen::Work
        };
        self.send(WorkCommand::Visible(true), cx);
        if notifications {
            self.send(
                WorkCommand::Notifications {
                    unread: self.state.unread_only,
                    after: None,
                },
                cx,
            );
            self.notices.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.list.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }
    pub(in crate::transport::desktop) fn hide(&mut self, cx: &mut Context<Self>) {
        self.visible = false;
        self.send(WorkCommand::Visible(false), cx);
    }
    pub(super) fn send(&mut self, command: WorkCommand, cx: &mut Context<Self>) -> bool {
        match self.handle.send(command) {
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
    fn apply(&mut self, state: Arc<WorkClientState>, window: &mut Window, cx: &mut Context<Self>) {
        if state.revision <= self.state.revision {
            return;
        }
        let identity_changed = state
            .sync
            .as_ref()
            .zip(self.state.sync.as_ref())
            .is_some_and(|(a, b)| a.store_identity != b.store_identity)
            || state.identity_changed && !self.state.identity_changed;
        self.state = state;
        if identity_changed {
            self.last_toast = 0;
            self.flights.clear();
            if let Some(form) = &self.form {
                form.update(cx, |form, cx| form.invalidate_binding(cx));
            }
            // Preserve editing entities, but require a fresh visible review before
            // any new command can be constructed for the replacement history.
            self.seen = None;
            self.delivery = None;
            self.attention = None;
            self.body_pin = None;
            self.pending_notice = None;
            self.pending_form = None;
        }
        self.list.update(cx, |list, cx| {
            list.delegate_mut().rows = self
                .state
                .pages
                .iter()
                .flat_map(|p| p.items.iter().map(Row::work))
                .collect();
            let selected = list
                .delegate()
                .selected_row()
                .map(gpui_kit::component::IndexPath::new);
            list.set_selected_index(selected, window, cx);
            cx.notify();
        });
        self.notices.update(cx, |list, cx| {
            list.delegate_mut().rows = self
                .state
                .notifications
                .as_ref()
                .map(|page| {
                    page.page
                        .items
                        .iter()
                        .map(|n| Row {
                            id: format!("notice-{}", n.id),
                            title: page
                                .goals
                                .get(&n.work_id)
                                .cloned()
                                .unwrap_or_else(|| "工作通知".into()),
                            subtitle: format!(
                                "{} · {}",
                                labels::notification(n),
                                labels::time(n.created_at_ms)
                            ),
                            target: Target::Notice(n.clone(), WorkStoreBinding::from(&page.sync)),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let selected = list
                .delegate()
                .selected_row()
                .map(gpui_kit::component::IndexPath::new);
            list.set_selected_index(selected, window, cx);
            cx.notify();
        });
        if let Some(id) = self.state.selected {
            if let Some(detail) = self.state.detail(id).cloned() {
                if self
                    .seen
                    .as_ref()
                    .is_none_or(|seen| seen.view.work_id != id)
                {
                    self.install_detail(detail, window, cx);
                } else if self
                    .seen
                    .as_ref()
                    .is_some_and(|seen| seen.view.revision == detail.view.revision)
                {
                    self.seen = Some(detail);
                }
            }
        }
        if let Some((work, delivery)) = &self.state.delivery {
            if self.seen.as_ref().is_some_and(|d| d.view.work_id == *work) && (self.delivery.as_ref().is_none_or(|d| d.version != delivery.version) || self.pending_notice.as_ref().is_some_and(|(n, _)| matches!(n.target, NotificationTarget::Delivery { version } if version == delivery.version) && self.body_pin.as_ref() != Some(&delivery.report))) {
                let delivery = delivery.clone(); self.delivery = Some(delivery.clone()); self.tab = Tab::Delivery;
                self.read_body(delivery.report.clone(), format!("交付 {} · 报告", delivery.version), cx);
            }
        }
        if let Some((work, attention)) = &self.state.attention {
            if self.seen.as_ref().is_some_and(|d| d.view.work_id == *work) && (self.attention.as_ref().is_none_or(|a| a.id != attention.id || a.revision != attention.revision) || self.pending_notice.as_ref().is_some_and(|(n, _)| matches!(n.target, NotificationTarget::Attention { id, .. } if id == attention.id) && self.body_pin.as_ref() != Some(&attention.question))) {
                let attention = attention.clone(); self.attention = Some(attention.clone()); self.tab = Tab::Overview;
                self.read_body(attention.question.clone(), "问题原文".into(), cx);
            }
        }
        if let Some(pending) = &self.pending_form {
            if let Some((work, revision, original)) = &self.state.form_source {
                if pending.detail.view.work_id == *work && pending.detail.view.revision == *revision
                {
                    let mode = if pending.reopen {
                        FormMode::Reopen {
                            detail: pending.detail.clone(),
                            original: original.clone(),
                        }
                    } else {
                        FormMode::Amend {
                            detail: pending.detail.clone(),
                            original: original.clone(),
                        }
                    };
                    self.pending_form = None;
                    self.install_form(mode, window, cx);
                }
            }
        }
        if let Some(form) = &self.form {
            form.update(cx, |form, cx| {
                form.update_receipts(&self.state.operations, cx)
            });
        }
        self.finish_notice(cx);
        if let Some(notice) = self
            .state
            .toast
            .as_ref()
            .filter(|n| n.id > self.last_toast)
            .cloned()
        {
            self.last_toast = notice.id;
            let same_visible_target = self.visible
                && self.screen == Screen::Work
                && self
                    .seen
                    .as_ref()
                    .is_some_and(|d| d.view.work_id == notice.work_id)
                && match notice.target {
                    NotificationTarget::Delivery { version } => {
                        self.tab == Tab::Delivery
                            && self.delivery.as_ref().is_some_and(|d| d.version == version)
                    }
                    NotificationTarget::Attention { id, revision } => {
                        self.tab == Tab::Overview
                            && self
                                .attention
                                .as_ref()
                                .is_some_and(|a| a.id == id && a.revision == revision)
                    }
                    _ => self
                        .seen
                        .as_ref()
                        .is_some_and(|d| d.view.revision >= notice.work_revision),
                };
            if !same_visible_target {
                let owner = cx.weak_entity();
                let binding =
                    WorkStoreBinding::from(self.state.sync.as_ref().expect("notification store"));
                let title = self
                    .state
                    .notifications
                    .as_ref()
                    .and_then(|p| p.goals.get(&notice.work_id))
                    .cloned()
                    .unwrap_or_else(|| "工作有新进展".into());
                window.push_notification(
                    Notification::new()
                        .id1::<Self>(format!("work-notice-{}", notice.id))
                        .title(title)
                        .message(labels::notification(&notice))
                        .autohide(true)
                        .on_click(move |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                this.open_notice(notice.clone(), binding.clone(), window, cx)
                            });
                        }),
                    cx,
                );
            }
        }
        cx.notify();
    }
    fn install_detail(
        &mut self,
        detail: Arc<WorkDetail>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = detail.view.work_id;
        if !self.drafts.contains_key(&id) && self.drafts.len() >= 32 {
            // Visiting a work creates an editor, but only actual human text
            // needs retention. Never evict a nonempty draft to admit another.
            self.drafts
                .retain(|_, draft| !draft.read(cx).value().is_empty());
        }
        if !self.drafts.contains_key(&id) && self.drafts.len() < 32 {
            self.drafts.insert(
                id,
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder("补充资料或回答问题")
                        .auto_grow(2, 6)
                        .submit_on_enter(false)
                }),
            );
        }
        self.delivery = detail.delivery.clone();
        self.attention = detail.attention.clone();
        self.seen = Some(detail);
    }
    pub(super) fn select(&mut self, id: WorkId, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = Screen::Work;
        self.narrow_detail = true;
        self.form_visible = false;
        self.pending_notice = None;
        self.pending_form = None;
        self.body_pin = None;
        self.delivery = None;
        self.attention = None;
        self.seen = None;
        self.tab = Tab::Overview;
        self.technical = false;
        if let Some(detail) = self.state.detail(id).cloned() {
            self.install_detail(detail, window, cx);
        }
        self.send(WorkCommand::Select(id), cx);
    }
    pub(super) fn current_version(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(detail) = self
            .state
            .selected
            .and_then(|id| self.state.detail(id))
            .cloned()
        {
            let id = detail.view.work_id;
            self.install_detail(detail, window, cx);
            self.body_pin = None;
            self.pending_notice = None;
            self.send(WorkCommand::Select(id), cx);
            if self.tab == Tab::Delivery {
                self.open_tab(Tab::Delivery, cx);
            }
        }
        self.send(WorkCommand::Refresh, cx);
    }
    pub(super) fn open_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.body_pin = None;
        if let Some(detail) = &self.seen {
            match tab {
                Tab::Overview => {}
                Tab::Delivery => {
                    if let Some(delivery) = self.delivery.clone() {
                        self.read_body(
                            delivery.report,
                            format!("交付 {} · 报告", delivery.version),
                            cx,
                        );
                    }
                }
                Tab::Records => {
                    self.send(
                        WorkCommand::History {
                            work: detail.view.work_id,
                            kind: self.history_kind,
                            after: None,
                        },
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }
    pub(super) fn read_body(&mut self, pin: RecordPin, title: String, cx: &mut Context<Self>) {
        if let Some(work) = self.seen.as_ref().map(|d| d.view.work_id) {
            self.body_pin = Some(pin.clone());
            self.body_title = title;
            self.send(
                WorkCommand::Body {
                    work,
                    pin,
                    offset: 0,
                    append: false,
                },
                cx,
            );
        }
    }
    pub(super) fn open_notice(
        &mut self,
        notice: WorkNotification,
        binding: WorkStoreBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.identity_changed
            || self.state.sync.as_ref().is_none_or(|sync| {
                sync.store_identity != binding.store_identity
                    || sync.change_cursor < binding.minimum_change_cursor
            })
        {
            self.error = Some("这条通知来自先前的工作历史，请从当前通知列表重新打开。".into());
            cx.notify();
            return;
        }
        self.visible = true;
        self.screen = Screen::Work;
        self.select(notice.work_id, window, cx);
        self.pending_notice = Some((notice.clone(), binding));
        self.send(WorkCommand::Visible(true), cx);
        cx.emit(WorkViewEvent::Reveal);
        match notice.target {
            NotificationTarget::Delivery { version } => {
                self.delivery = None;
                self.send(
                    WorkCommand::Delivery {
                        work: notice.work_id,
                        version,
                    },
                    cx,
                );
            }
            NotificationTarget::Attention { id, .. } => {
                self.attention = None;
                self.send(
                    WorkCommand::Attention {
                        work: notice.work_id,
                        id,
                    },
                    cx,
                );
            }
            _ => {}
        }
    }
    fn finish_notice(&mut self, cx: &mut Context<Self>) {
        let Some((notice, binding)) = &self.pending_notice else {
            return;
        };
        if !self.visible
            || self
                .seen
                .as_ref()
                .is_none_or(|d| d.view.work_id != notice.work_id)
        {
            return;
        }
        let body_loaded = |pin: &RecordPin| {
            self.state
                .body
                .as_ref()
                .is_some_and(|b| b.work_id == notice.work_id && &b.pin == pin)
        };
        let ready = match notice.target {
            NotificationTarget::Delivery { version } => self
                .delivery
                .as_ref()
                .is_some_and(|d| d.version == version && body_loaded(&d.report)),
            NotificationTarget::Attention { id, .. } => self
                .attention
                .as_ref()
                .is_some_and(|a| a.id == id && body_loaded(&a.question)),
            _ => true,
        };
        if ready {
            let id = notice.id;
            if self.send(
                WorkCommand::Read {
                    request: ReadNotifications::Ids { ids: vec![id] },
                    binding: binding.clone(),
                },
                cx,
            ) {
                self.pending_notice = None;
            }
        }
    }
    pub(super) fn open_form(
        &mut self,
        mode: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &self.form {
            if !form
                .read(cx)
                .matches_target(mode, self.seen.as_ref().map(|d| d.view.work_id))
            {
                self.error =
                    Some("正在显示先前保留的草稿。完成或放弃该草稿后，可打开新的表单。".into());
            }
            self.form_visible = true;
            if let Some(form) = &self.form {
                form.update(cx, |f, cx| f.focus(window, cx));
            }
            cx.notify();
            return;
        }
        if let Some(reopen) = mode {
            if let Some(detail) = self.seen.clone() {
                self.pending_form = Some(PendingForm {
                    detail: detail.clone(),
                    reopen,
                });
                self.send(WorkCommand::LoadSpec(detail), cx);
            }
        } else {
            self.install_form(
                FormMode::Create {
                    related: None,
                    pins: Vec::new(),
                },
                window,
                cx,
            );
        }
    }
    pub(super) fn related_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.is_some() {
            self.form_visible = true;
            self.error = Some("已有保留的草稿，请先完成或放弃该草稿，再创建关联工作".into());
            cx.notify();
            return;
        }
        if let (Some(detail), Some(delivery)) = (&self.seen, &self.delivery) {
            self.install_form(
                FormMode::Create {
                    related: Some(detail.view.work_id),
                    pins: delivery
                        .artifacts
                        .iter()
                        .map(|a| a.artifact.clone())
                        .collect(),
                },
                window,
                cx,
            );
        }
    }
    fn install_form(&mut self, mode: FormMode, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sync) = &self.state.sync else {
            return;
        };
        let store_identity = match &mode {
            FormMode::Amend { detail, .. } | FormMode::Reopen { detail, .. } => {
                detail.sync.store_identity.clone()
            }
            _ => sync.store_identity.clone(),
        };
        let form = cx.new(|cx| WorkForm::new(mode, store_identity, window, cx));
        self._form_events = Some(
            cx.subscribe_in(&form, window, |this, _, event, window, cx| match event {
                FormEvent::Submit {
                    draft_key,
                    store_identity,
                    request,
                } => {
                    this.send(
                        WorkCommand::Submit {
                            draft_key: draft_key.clone(),
                            store_identity: store_identity.clone(),
                            request: request.clone(),
                        },
                        cx,
                    );
                }
                FormEvent::Close => {
                    this.form_visible = false;
                    this.list.update(cx, |s, cx| s.focus(window, cx));
                    cx.notify();
                }
            }),
        );
        form.update(cx, |form, cx| form.focus(window, cx));
        self.form = Some(form);
        self.form_visible = true;
        cx.notify();
    }
    pub(super) fn submit_action(
        &mut self,
        detail: Arc<WorkDetail>,
        action: WorkUserAction,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if text.trim().is_empty() {
            self.error = Some("请先填写回答或补充资料".into());
            cx.notify();
            return;
        }
        let mut request = Submission::Command {
            work_id: detail.view.work_id,
            body: WorkCommandRequest {
                operation_id: OperationId::new(),
                expected_revision: detail.view.revision,
                text,
                action,
            },
        };
        let key = request.semantic_key();
        let id = *self
            .flights
            .entry(key.clone())
            .or_insert_with(OperationId::new);
        request.set_operation(id);
        if self.flights.len() > 64 {
            self.flights.retain(|fingerprint, _| fingerprint == &key);
        }
        self.send(
            WorkCommand::Submit {
                draft_key: format!("direct/{}", detail.view.work_id),
                store_identity: detail.sync.store_identity.clone(),
                request,
            },
            cx,
        );
    }
    pub(super) fn action(
        &mut self,
        kind: WorkActionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.seen.clone() else {
            return;
        };
        if !detail
            .actions
            .iter()
            .any(|hint| hint.action == kind && hint.available)
        {
            return;
        }
        let draft = self
            .drafts
            .get(&detail.view.work_id)
            .map(|e| e.read(cx).value().to_string())
            .unwrap_or_default();
        let (action, text) = match kind {
            WorkActionKind::Amend => {
                self.open_form(Some(false), window, cx);
                return;
            }
            WorkActionKind::Reopen => {
                self.open_form(Some(true), window, cx);
                return;
            }
            WorkActionKind::ArchiveEnvironment => (
                WorkUserAction::ArchiveEnvironment,
                "归档工作副本并保留交付。".into(),
            ),
            WorkActionKind::CleanEnvironment => {
                let owner = cx.weak_entity();
                window.open_alert_dialog(cx, move |alert, _, _| {
                    let owner = owner.clone();
                    let detail = detail.clone();
                    alert
                        .title("清理已归档的工作副本？")
                        .child("系统会检查未保存的修改。已冻结的代码和验证记录仍可查阅。")
                        .confirm()
                        .ok_text("清理副本")
                        .cancel_text("保留副本")
                        .ok_variant(ButtonVariant::Danger)
                        .on_ok(move |_, _, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                this.submit_action(
                                    detail.clone(),
                                    WorkUserAction::CleanEnvironment,
                                    "清理已归档的工作副本。".into(),
                                    cx,
                                )
                            });
                            true
                        })
                });
                return;
            }
            WorkActionKind::Pause => (
                WorkUserAction::Pause,
                "暂停此工作，保留输入和交付历史。".into(),
            ),
            WorkActionKind::Resume => (
                WorkUserAction::Resume,
                "明确继续此工作，使用当前授权和剩余预算。".into(),
            ),
            WorkActionKind::Retry => (WorkUserAction::Retry, "明确重试此工作的执行。".into()),
            WorkActionKind::Cancel => {
                let owner = cx.weak_entity();
                let title = format!(
                    "取消“{}”？",
                    detail.goal.text.chars().take(60).collect::<String>()
                );
                window.open_alert_dialog(cx, move |alert, _, _| { let owner = owner.clone(); let detail = detail.clone(); alert.title(title.clone()).child("取消后本轮不再继续；正在执行的工作会停止并结算。已有资料和交付会保留，后续继续需要明确重新开启。").confirm().ok_text("取消工作").cancel_text("保留工作").ok_variant(ButtonVariant::Danger).on_ok(move |_, _, cx| { let _ = owner.update(cx, |this, cx| this.submit_action(detail.clone(), WorkUserAction::Cancel, "明确取消此工作，保留已有资料与交付历史。".into(), cx)); true }) });
                return;
            }
            WorkActionKind::Append => (
                WorkUserAction::Append {
                    purpose: InputPurpose::Material,
                },
                draft,
            ),
            WorkActionKind::Answer | WorkActionKind::AnswerAndResume => {
                let Some(attention) = &self.attention else {
                    return;
                };
                let action = if kind == WorkActionKind::Answer {
                    WorkUserAction::Answer {
                        attention: attention.id,
                        expected_attention_revision: attention.revision,
                    }
                } else {
                    WorkUserAction::FollowUp {
                        amendment: None,
                        purpose: InputPurpose::Answer,
                        resume: true,
                        answer: Some(AttentionVersion {
                            attention: attention.id,
                            revision: attention.revision,
                        }),
                    }
                };
                (action, draft)
            }
            WorkActionKind::Accept => {
                let Some(delivery) = &self.delivery else {
                    return;
                };
                (
                    WorkUserAction::Accept {
                        cycle_no: delivery.cycle_no,
                        spec_revision: delivery.spec_revision,
                        delivery_version: delivery.version,
                    },
                    format!(
                        "验收已阅读的交付 {}，工作轮次 {}，要求版本 {}。",
                        delivery.version, delivery.cycle_no, delivery.spec_revision
                    ),
                )
            }
        };
        self.submit_action(detail, action, text, cx);
    }
    pub(super) fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(body) = self
            .state
            .body
            .as_ref()
            .filter(|b| Some(&b.pin) == self.body_pin.as_ref())
            .cloned()
        else {
            return;
        };
        if self.state.exporting {
            return;
        }
        let name = match &body.record.kind {
            ContentKind::Artifact { title, .. } => format!("{title}.md"),
            _ => "工作报告.md".into(),
        };
        let name = std::path::Path::new(&name)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("工作报告.md")
            .to_owned();
        let path = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let choice = cx.prompt_for_new_path(&path, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let result = choice.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(Some(target))) => {
                    if target.exists() {
                        let owner = cx.weak_entity();
                        let command = WorkCommand::Export {
                            work: body.work_id,
                            record: body.record.clone(),
                            target: target.clone(),
                            overwrite: true,
                        };
                        window.open_alert_dialog(cx, move |alert, _, _| {
                            let owner = owner.clone();
                            let command = command.clone();
                            alert
                                .title(format!(
                                    "替换“{}”？",
                                    target.file_name().unwrap_or_default().to_string_lossy()
                                ))
                                .child("已选版本将完整校验后保存，并替换这个文件。")
                                .confirm()
                                .ok_text("替换")
                                .cancel_text("保留文件")
                                .ok_variant(ButtonVariant::Danger)
                                .on_ok(move |_, _, cx| {
                                    let _ = owner.update(cx, |this, cx| {
                                        this.send(command.clone(), cx);
                                    });
                                    true
                                })
                        });
                    } else {
                        this.send(
                            WorkCommand::Export {
                                work: body.work_id,
                                record: body.record,
                                target,
                                overwrite: false,
                            },
                            cx,
                        );
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    this.error = Some(format!("无法选择保存位置：{error}"));
                    cx.notify();
                }
                Err(_) => {}
            });
        })
        .detach();
    }
}
impl Focusable for WorkWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
