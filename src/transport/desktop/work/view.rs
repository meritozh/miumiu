//! Retain the reviewed work revision and draft separately from the daemon's latest projection.
use super::super::Section;
use super::{
    client::{WorkCommand, WorkHandle},
    form::{FormEvent, FormMode, WorkForm},
    outbox::Submission,
    state::{RecordKind, SpecRequest, WorkClientState},
};
use crate::work::*;
use miumiu_core::WorkId;
use mmdb::{context::RecordPin, native_memory::OperationId};
use nsh_core::prelude::*;
use std::{collections::HashMap, rc::Rc, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Overview,
    Delivery,
    Records,
}
/// Identifies the authority the button actually showed. A press queued while
/// another review mounts cannot grant consent to that later revision.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ReviewTarget {
    work: WorkId,
    store: String,
    revision: u64,
    delivery: Option<(u64, u64, u64)>,
    attention: Option<(u64, u64)>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReviewRecord {
    Delivery { work: WorkId, version: u64 },
    Attention { work: WorkId, id: u64 },
}
struct PendingForm {
    request: SpecRequest,
    detail: Arc<WorkDetail>,
    reopen: bool,
}

pub(super) struct WorkWorkspace {
    pub(super) handle: WorkHandle,
    pub(super) state: Arc<WorkClientState>,
    pub(super) seen: Option<Arc<WorkDetail>>,
    pub(super) delivery: Option<Delivery>,
    pub(super) attention: Option<Attention>,
    pub(super) body_pin: Option<RecordPin>,
    pub(super) body_title: String,
    pub(super) tab: Tab,
    pub(super) drafts: HashMap<WorkId, String>,
    pub(super) form: Option<Rc<WorkForm>>,
    pub(super) form_visible: bool,
    pub(super) error: Option<String>,
    pub(super) technical: bool,
    pub(super) history_kind: RecordKind,
    pub(super) narrow_detail: bool,
    pub(super) toast: Option<(WorkNotification, WorkStoreBinding)>,
    pending_notice: Option<(WorkNotification, WorkStoreBinding)>,
    pending_form: Option<PendingForm>,
    requested_record: Option<ReviewRecord>,
    flights: HashMap<String, OperationId>,
    last_toast: u64,
    visible: bool,
    wanted: Option<WorkId>,
}

/// Every callback runs against the window's model. Remote updates refresh the
/// projections while the form and composer keep their native editor owners.
#[derive(Clone, Copy)]
pub(super) struct Controller {
    pub(super) model: Stored<WorkWorkspace>,
    pub(super) revision: Signal<u64>,
    pub(super) section: Signal<Section>,
    owner: Owner,
}
impl Controller {
    pub(super) fn update(self, f: impl FnOnce(&mut WorkWorkspace)) {
        batch(|| {
            self.model.with(f);
            self.revision.update(|n| *n += 1);
        });
    }
    pub(super) fn send(self, command: WorkCommand) {
        self.update(|w| {
            w.send(command);
        });
    }
    pub(super) fn notice(self, notice: WorkNotification, binding: WorkStoreBinding) {
        self.update(|w| {
            if w.open_notice(notice, binding) {
                self.section.set(Section::Work);
            }
        });
    }
    pub(super) fn region(
        self,
        render: impl Fn(&WorkWorkspace) -> AnyElement + 'static,
    ) -> AnyElement {
        dynamic(move || {
            self.revision.get();
            self.model.with(|w| render(w))
        })
    }
    pub(super) fn form_event(self, key: &str, event: FormEvent) {
        self.update(|w| {
            if !w.has_visible_form(key) {
                return;
            }
            match event {
                FormEvent::Close => w.leave_form(false),
                FormEvent::Submit {
                    draft_key,
                    store_identity,
                    request,
                } => {
                    w.send(WorkCommand::Submit {
                        draft_key,
                        store_identity,
                        request,
                    });
                }
            }
        });
    }
}

pub(in crate::transport::desktop) fn workspace(
    handle: WorkHandle,
    section: Signal<Section>,
    unread: Signal<u64>,
) -> AnyElement {
    let mut updates = handle.snapshots();
    let state = updates.borrow_and_update().clone();
    unread.set(state.notifications.as_ref().map_or(0, |n| n.unread_count));
    let model = stored(WorkWorkspace::new(handle, state));
    let ui = Controller {
        model,
        section,
        revision: signal(0),
        owner: Owner::current(),
    };
    spawn(async move {
        while updates.changed().await.is_ok() {
            let state = updates.borrow_and_update().clone();
            unread.set(state.notifications.as_ref().map_or(0, |n| n.unread_count));
            ui.update(|w| w.apply(state, section.get_untracked()));
        }
    });
    effect(move || {
        let active = section.get();
        ui.update(|w| {
            w.visible = active != Section::Chat;
            if active != Section::Work {
                w.pending_form = None;
            }
            w.send(WorkCommand::Visible(w.visible));
            if active == Section::Notifications {
                w.send(WorkCommand::Notifications {
                    unread: w.state.unread_only,
                    after: None,
                });
            }
        });
    });
    effect(move || {
        if lifecycle() == nsh_core::platform::Lifecycle::Active
            && section.get_untracked() != Section::Chat
        {
            ui.send(WorkCommand::Refresh);
        }
    });
    super::panels::surface(ui)
}

impl WorkWorkspace {
    fn new(handle: WorkHandle, state: Arc<WorkClientState>) -> Self {
        Self {
            handle,
            state,
            seen: None,
            delivery: None,
            attention: None,
            body_pin: None,
            body_title: String::new(),
            tab: Tab::Overview,
            drafts: HashMap::new(),
            form: None,
            form_visible: false,
            error: None,
            technical: false,
            history_kind: RecordKind::Events,
            narrow_detail: false,
            pending_notice: None,
            pending_form: None,
            requested_record: None,
            flights: HashMap::new(),
            last_toast: 0,
            toast: None,
            visible: false,
            wanted: None,
        }
    }

    pub(super) fn send(&mut self, command: WorkCommand) -> bool {
        self.error = self.handle.send(command).err();
        self.error.is_none()
    }
    fn apply(&mut self, state: Arc<WorkClientState>, section: Section) {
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
            self.toast = None;
            self.wanted = None;
            self.flights.clear();
            if let Some(form) = &self.form {
                form.invalidate_binding();
            }
            // Preserve editing entities, but require a fresh visible review before
            // any new command can be constructed for the replacement history.
            self.seen = None;
            self.delivery = None;
            self.attention = None;
            self.body_pin = None;
            self.pending_notice = None;
            self.requested_record = None;
            self.pending_form = None;
        }
        if let Some(id) = self.state.selected.filter(|id| Some(*id) == self.wanted) {
            if let Some(detail) = self.state.detail(id).cloned() {
                if self
                    .seen
                    .as_ref()
                    .is_none_or(|seen| seen.view.work_id != id)
                {
                    self.install_detail(detail);
                } else if self
                    .seen
                    .as_ref()
                    .is_some_and(|seen| seen.view.revision == detail.view.revision)
                {
                    self.seen = Some(detail);
                }
            }
        }
        self.apply_requested_record();
        if let Some(pending) = &self.pending_form {
            if let Some((request, original)) = &self.state.form_source {
                if &pending.request == request && self.form.is_none() {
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
                    self.install_form(mode);
                }
            }
        }
        if let Some(form) = &self.form {
            form.update_receipts(&self.state.operations);
        }
        if section == Section::Work {
            self.finish_notice();
        }
        if let Some(notice) = self
            .state
            .toast
            .as_ref()
            .filter(|n| n.id > self.last_toast)
            .cloned()
        {
            self.last_toast = notice.id;
            let same_visible_target = self.visible
                && section == Section::Work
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
                if let Some(sync) = &self.state.sync {
                    self.toast = Some((notice, WorkStoreBinding::from(sync)));
                }
            }
        }
    }
    pub(super) fn request_record(&mut self, target: ReviewRecord) {
        let command = match target {
            ReviewRecord::Delivery { work, version } => WorkCommand::Delivery { work, version },
            ReviewRecord::Attention { work, id } => WorkCommand::Attention { work, id },
        };
        if self.send(command) {
            self.requested_record = Some(target);
            self.body_pin = None;
        }
    }

    fn apply_requested_record(&mut self) {
        let Some(work) = self.seen.as_ref().map(|detail| detail.view.work_id) else {
            return;
        };
        let (pin, title) = match self.requested_record {
            Some(ReviewRecord::Delivery {
                work: expected,
                version,
            }) if expected == work => {
                let Some((_, delivery)) = self
                    .state
                    .delivery
                    .as_ref()
                    .filter(|(id, d)| *id == work && d.version == version)
                else {
                    return;
                };
                let pin = delivery.report.clone();
                self.delivery = Some(delivery.clone());
                self.tab = Tab::Delivery;
                (pin, format!("交付 {version} · 报告"))
            }
            Some(ReviewRecord::Attention { work: expected, id }) if expected == work => {
                let Some((_, attention)) = self
                    .state
                    .attention
                    .as_ref()
                    .filter(|(owner, a)| *owner == work && a.id == id)
                else {
                    return;
                };
                let pin = attention.question.clone();
                self.attention = Some(attention.clone());
                self.tab = Tab::Overview;
                (pin, "问题原文".into())
            }
            _ => return,
        };
        self.requested_record = None;
        self.read_body(pin, title);
    }

    fn install_detail(&mut self, detail: Arc<WorkDetail>) {
        let id = detail.view.work_id;
        if !self.drafts.contains_key(&id) && self.drafts.len() >= 32 {
            // Visiting a work creates an editor, but only actual human text
            // needs retention. Never evict a nonempty draft to admit another.
            self.drafts.retain(|_, draft| !draft.is_empty());
        }
        if self.drafts.len() < 32 {
            self.drafts.entry(id).or_default();
        }
        self.delivery = detail.delivery.clone();
        self.attention = detail.attention.clone();
        self.seen = Some(detail);
    }
    pub(super) fn select(&mut self, id: WorkId) {
        self.wanted = Some(id);
        self.narrow_detail = true;
        self.form_visible = false;
        self.pending_notice = None;
        self.requested_record = None;
        self.pending_form = None;
        self.body_pin = None;
        self.delivery = None;
        self.attention = None;
        self.seen = None;
        self.tab = Tab::Overview;
        self.technical = false;
        if let Some(detail) = self.state.detail(id).cloned() {
            self.install_detail(detail);
        }
        self.send(WorkCommand::Select(id));
    }
    pub(super) fn current_version(&mut self) {
        self.pending_form = None;
        if let Some(detail) = self
            .state
            .selected
            .and_then(|id| self.state.detail(id))
            .cloned()
        {
            let id = detail.view.work_id;
            self.install_detail(detail);
            self.body_pin = None;
            self.pending_notice = None;
            self.requested_record = None;
            self.send(WorkCommand::Select(id));
            if self.tab == Tab::Delivery {
                self.open_tab(Tab::Delivery);
            }
        }
        self.send(WorkCommand::Refresh);
    }
    pub(super) fn open_tab(&mut self, tab: Tab) {
        self.pending_form = None;
        self.requested_record = None;
        self.pending_notice = None;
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
                        );
                    }
                }
                Tab::Records => {
                    self.send(WorkCommand::History {
                        work: detail.view.work_id,
                        kind: self.history_kind,
                        after: None,
                    });
                }
            }
        }
    }
    pub(super) fn read_body(&mut self, pin: RecordPin, title: String) {
        if let Some(work) = self.seen.as_ref().map(|d| d.view.work_id) {
            self.body_pin = Some(pin.clone());
            self.body_title = title;
            self.send(WorkCommand::Body {
                work,
                pin,
                offset: 0,
                append: false,
            });
        }
    }
    pub(super) fn open_notice(
        &mut self,
        notice: WorkNotification,
        binding: WorkStoreBinding,
    ) -> bool {
        if self.state.identity_changed
            || self.state.sync.as_ref().is_none_or(|sync| {
                sync.store_identity != binding.store_identity
                    || sync.change_cursor < binding.minimum_change_cursor
            })
        {
            self.error = Some("这条通知来自先前的工作历史，请从当前通知列表重新打开。".into());

            return false;
        }
        self.visible = true;
        self.toast = None;
        self.select(notice.work_id);
        self.pending_notice = Some((notice.clone(), binding));
        self.send(WorkCommand::Visible(true));

        match notice.target {
            NotificationTarget::Delivery { version } => {
                self.delivery = None;
                self.request_record(ReviewRecord::Delivery {
                    work: notice.work_id,
                    version,
                });
            }
            NotificationTarget::Attention { id, .. } => {
                self.attention = None;
                self.request_record(ReviewRecord::Attention {
                    work: notice.work_id,
                    id,
                });
            }
            _ => {}
        }
        true
    }
    fn finish_notice(&mut self) {
        let Some((notice, binding)) = &self.pending_notice else {
            return;
        };
        if !self.visible
            || self.form_visible
            || self
                .seen
                .as_ref()
                .is_none_or(|d| d.view.work_id != notice.work_id)
        {
            return;
        }
        let body_loaded = |pin: &RecordPin| {
            self.body_pin.as_ref() == Some(pin)
                && self
                    .state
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
            if self.send(WorkCommand::Read {
                request: ReadNotifications::Ids { ids: vec![id] },
                binding: binding.clone(),
            }) {
                self.pending_notice = None;
            }
        }
    }
    pub(super) fn has_visible_form(&self, key: &str) -> bool {
        self.form_visible && self.form.as_ref().is_some_and(|f| f.draft_key() == key)
    }

    pub(super) fn leave_form(&mut self, discard: bool) {
        self.pending_form = None;
        self.form_visible = false;
        if discard {
            self.form = None;
        }
    }

    pub(super) fn open_form(&mut self, mode: Option<bool>) {
        self.pending_form = None;
        if let Some(form) = &self.form {
            if !form.matches_target(mode, self.seen.as_ref().map(|d| d.view.work_id)) {
                self.error =
                    Some("正在显示先前保留的草稿。完成或放弃该草稿后，可打开新的表单。".into());
            }
            self.form_visible = true;

            return;
        }
        if let Some(reopen) = mode {
            if let Some(detail) = self.seen.clone() {
                let request = SpecRequest {
                    id: uuid::Uuid::new_v4(),
                    work: detail.view.work_id,
                    revision: detail.view.revision,
                    store: detail.sync.store_identity.clone(),
                };
                if self.send(WorkCommand::LoadSpec(request.clone(), detail.clone())) {
                    self.pending_form = Some(PendingForm {
                        request,
                        detail,
                        reopen,
                    });
                }
            }
        } else {
            self.install_form(FormMode::Create {
                related: None,
                pins: Vec::new(),
            });
        }
    }
    pub(super) fn related_form(&mut self) {
        self.pending_form = None;
        if self.form.is_some() {
            self.form_visible = true;
            self.error = Some("已有保留的草稿，请先完成或放弃该草稿，再创建关联工作".into());

            return;
        }
        if let (Some(detail), Some(delivery)) = (&self.seen, &self.delivery) {
            self.install_form(FormMode::Create {
                related: Some(detail.view.work_id),
                pins: delivery
                    .artifacts
                    .iter()
                    .map(|a| a.artifact.clone())
                    .collect(),
            });
        }
    }
    fn install_form(&mut self, mode: FormMode) {
        self.pending_form = None;
        let Some(sync) = &self.state.sync else {
            return;
        };
        let store_identity = match &mode {
            FormMode::Amend { detail, .. } | FormMode::Reopen { detail, .. } => {
                detail.sync.store_identity.clone()
            }
            _ => sync.store_identity.clone(),
        };
        self.form = Some(Rc::new(WorkForm::new(mode, store_identity)));
        self.form_visible = true;
    }
    pub(super) fn submit_action(
        &mut self,
        detail: Arc<WorkDetail>,
        action: WorkUserAction,
        text: String,
    ) {
        if text.trim().is_empty() {
            self.error = Some("请先填写回答或补充资料".into());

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
        self.send(WorkCommand::Submit {
            draft_key: format!("direct/{}", detail.view.work_id),
            store_identity: detail.sync.store_identity.clone(),
            request,
        });
    }
    pub(super) fn review_target(&self, kind: WorkActionKind) -> Option<ReviewTarget> {
        let detail = self.seen.as_ref()?;
        let delivery = if kind == WorkActionKind::Accept {
            let d = self.delivery.as_ref()?;
            Some((d.cycle_no, d.spec_revision, d.version))
        } else {
            None
        };
        let attention = if matches!(
            kind,
            WorkActionKind::Answer | WorkActionKind::AnswerAndResume
        ) {
            let a = self.attention.as_ref()?;
            Some((a.id, a.revision))
        } else {
            None
        };
        Some(ReviewTarget {
            work: detail.view.work_id,
            store: detail.sync.store_identity.clone(),
            revision: detail.view.revision,
            delivery,
            attention,
        })
    }
    pub(super) fn action(&mut self, kind: WorkActionKind, expected: &ReviewTarget, ui: Controller) {
        if !self.state.connected
            || self.state.identity_changed
            || self.review_target(kind).as_ref() != Some(expected)
        {
            self.error = Some("所见工作版本已经变化，请重新核对后操作。".into());
            return;
        }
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
            .cloned()
            .unwrap_or_default();
        let (action, text) = match kind {
            WorkActionKind::Amend => {
                self.open_form(Some(false));
                return;
            }
            WorkActionKind::Reopen => {
                self.open_form(Some(true));
                return;
            }
            WorkActionKind::ArchiveEnvironment => (
                WorkUserAction::ArchiveEnvironment,
                "归档工作副本并保留交付。".into(),
            ),
            WorkActionKind::CleanEnvironment => {
                let title: String = "清理已归档的工作副本？".into();
                ui.confirm(
                    title,
                    "系统会检查未保存的修改。已冻结的代码和验证记录仍可查阅。",
                    "清理副本",
                    "保留副本",
                    move |w| {
                        w.submit_action(
                            detail,
                            WorkUserAction::CleanEnvironment,
                            "清理已归档的工作副本。".into(),
                        )
                    },
                );
                return;
            }
            WorkActionKind::ApprovePlan => (
                WorkUserAction::ReviewPlan { approved: true },
                "批准当前版本的目标计划与轮次额度。".into(),
            ),
            WorkActionKind::RequestPlanChanges => (
                WorkUserAction::ReviewPlan { approved: false },
                "要求修改当前目标计划，并暂停依据此计划的后续执行。".into(),
            ),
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
                let title: String = format!(
                    "取消“{}”？",
                    detail.goal.text.chars().take(60).collect::<String>()
                );
                ui.confirm(
                    title,
                    "取消后本轮停止并结算，已有资料和交付会保留。",
                    "取消工作",
                    "保留工作",
                    move |w| {
                        w.submit_action(
                            detail,
                            WorkUserAction::Cancel,
                            "明确取消此工作，保留已有资料与交付历史。".into(),
                        )
                    },
                );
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
        self.submit_action(detail, action, text);
    }
}
impl Controller {
    fn confirm(
        self,
        title: String,
        description: &'static str,
        ok: &'static str,
        cancel: &'static str,
        submit: impl FnOnce(&mut WorkWorkspace) + 'static,
    ) {
        self.owner.run(|| {
            spawn(async move {
                match miumiu_ui::work::confirm(title, description, ok, cancel).await {
                    Ok(true) => self.update(submit),
                    Ok(false) => {}
                    Err(e) => self.update(|w| w.error = Some(e)),
                }
            })
        });
    }

    pub(super) fn export(self) {
        let body = self.model.with(|w| {
            w.state
                .body
                .as_ref()
                .filter(|b| {
                    !w.state.exporting
                        && w.body_pin.as_ref() == Some(&b.pin)
                        && w.seen.as_ref().is_some_and(|d| d.view.work_id == b.work_id)
                })
                .map(|body| (body.work_id, body.record.clone()))
        });
        let Some((work, record)) = body else { return };
        let name = match &record.kind {
            ContentKind::Artifact { title, .. } => format!("{title}.md"),
            _ => "工作报告.md".to_string(),
        };
        let name = std::path::Path::new(&name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("工作报告.md")
            .to_owned();
        self.owner.run(|| {
            spawn(async move {
                let target =
                    match pick_save_path(nsh_core::file_dialog::SaveDialog::new().file_name(name))
                        .await
                    {
                        Ok(Some(path)) => path,
                        Ok(None) => return,
                        Err(e) => {
                            self.update(|w| w.error = Some(format!("无法选择保存位置：{e}")));
                            return;
                        }
                    };
                let overwrite = target.exists();
                let title = format!(
                    "替换“{}”？",
                    target.file_name().unwrap_or_default().to_string_lossy()
                );
                let command = WorkCommand::Export {
                    work,
                    record,
                    target,
                    overwrite,
                };
                if overwrite {
                    self.confirm(
                        title,
                        "校验所选版本后将替换这个文件。",
                        "替换",
                        "保留文件",
                        move |w| {
                            w.send(command);
                        },
                    );
                } else {
                    self.send(command);
                }
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        runtime::store::RuntimeStore,
        tools::sandbox::{Sandbox, SandboxLimits},
    };
    use mmdb::native_memory::MemoryDatabase;

    #[test]
    fn late_spec_load_cannot_replace_a_new_draft_or_fulfill_a_later_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(dir.path().join("state")).unwrap());
        let db = Arc::new(MemoryDatabase::create_context(dir.path().join("context")).unwrap());
        let engine = Arc::new(WorkEngine::new(store, db, "local-user").unwrap());
        let sandbox = Sandbox::new(dir.path().to_path_buf(), SandboxLimits::default()).unwrap();
        let runtime = WorkRuntime::new(engine, sandbox);
        runtime.open_admission();
        let features = crate::features::research_profile().snapshot().unwrap();
        let original = ResearchSpec {
            personal_goal: None,
            harness: Default::default(),
            coding: None,
            goal: "比较资料".into(),
            requirements: vec!["报告".into()],
            constraints: vec![],
            directories: vec![dir.path().canonicalize().unwrap()],
            web_origins: vec![],
            completion: CompletionPolicy::HumanReview,
            budget: WorkBudget::default(),
        };
        let id = runtime
            .create(
                features.clone(),
                WorkCreateRequest {
                    operation_id: OperationId::new(),
                    spec: original.clone(),
                    related_work: None,
                    related_artifacts: vec![],
                },
            )
            .unwrap()
            .work_id;
        let detail = runtime.detail(id, &features).unwrap();
        let mut state = WorkClientState {
            sync: Some(detail.sync.clone()),
            connected: true,
            available: true,
            selected: Some(id),
            ..Default::default()
        };
        state.apply_detail(detail);
        let (handle, _actor) = super::super::channel();
        let mut window = WorkWorkspace::new(handle, Arc::new(state.clone()));
        window.select(id);
        window.open_form(Some(false));
        let abandoned = window.pending_form.as_ref().unwrap().request.clone();
        window.open_form(None);
        let created = window.form.clone().unwrap();
        let response =
            |window: &mut WorkWorkspace, state: &mut WorkClientState, request: SpecRequest| {
                state.revision += 1;
                state.form_source = Some((request, original.clone()));
                window.apply(Arc::new(state.clone()), Section::Work);
            };
        response(&mut window, &mut state, abandoned);
        assert!(Rc::ptr_eq(window.form.as_ref().unwrap(), &created));
        window.leave_form(true);
        window.open_form(Some(false));
        let amend = window.pending_form.as_ref().unwrap().request.clone();
        window.open_form(Some(true));
        let reopen = window.pending_form.as_ref().unwrap().request.clone();
        response(&mut window, &mut state, amend);
        assert!(window.form.is_none());
        response(&mut window, &mut state, reopen);
        let active = window.form.as_ref().unwrap();
        assert!(active.matches_target(Some(true), Some(id)));
        assert_ne!(active.draft_key(), created.draft_key());
        window.leave_form(true);

        window.open_form(Some(false));
        let abandoned = window.pending_form.as_ref().unwrap().request.clone();
        window.leave_form(false);
        response(&mut window, &mut state, abandoned);
        assert!(window.form.is_none());
        state.reset_projection();
        assert!(state.form_source.is_none());
    }
}
