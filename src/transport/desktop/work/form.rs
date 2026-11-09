//! Retained editor state. The opening version is immutable; refreshes never
//! replace a human draft or rebase an amendment onto a newer agreement.
use super::outbox::Submission;
use crate::work::*;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Textarea, TextareaState},
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, Disableable as _, StyledExt as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, App, AppContext as _, Context, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Styled, Window,
};
use miumiu_core::WorkId;
use mmdb::{context::RecordPin, native_memory::OperationId};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

#[derive(Clone)]
pub(super) enum FormMode {
    Create {
        related: Option<WorkId>,
        pins: Vec<RecordPin>,
    },
    Amend {
        detail: Arc<WorkDetail>,
        original: ResearchSpec,
    },
    Reopen {
        detail: Arc<WorkDetail>,
        original: ResearchSpec,
    },
}
impl FormMode {
    fn title(&self) -> &'static str {
        match self {
            Self::Create {
                related: Some(_), ..
            } => "创建关联工作",
            Self::Create { .. } => "创建工作",
            Self::Amend { .. } => "修改要求",
            Self::Reopen { .. } => "重新开启工作",
        }
    }
    fn original(&self) -> Option<&ResearchSpec> {
        match self {
            Self::Amend { original, .. } | Self::Reopen { original, .. } => Some(original),
            _ => None,
        }
    }
}
pub(super) enum FormEvent {
    Submit {
        draft_key: String,
        store_identity: String,
        request: Submission,
    },
    Close,
}
struct TextRow {
    id: String,
    reference: Option<RecordPin>,
    original: String,
    editor: Entity<TextareaState>,
    removed: bool,
}
pub(super) struct WorkForm {
    mode: FormMode,
    store_identity: String,
    draft_key: String,
    goal: Entity<TextareaState>,
    requirements: Vec<TextRow>,
    constraints: Vec<TextRow>,
    coding: bool,
    project_root: Entity<TextareaState>,
    base: Entity<TextareaState>,
    shell: bool,
    directories: Entity<TextareaState>,
    origins: Entity<TextareaState>,
    calls: Entity<TextareaState>,
    tokens: Entity<TextareaState>,
    seconds: Entity<TextareaState>,
    automatic: bool,
    flight: Option<(String, OperationId)>,
    error: Option<String>,
    receipt: Option<String>,
    busy: bool,
    invalidated: bool,
}
impl EventEmitter<FormEvent> for WorkForm {}
fn editor(
    value: &str,
    placeholder: &str,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TextareaState> {
    cx.new(|cx| {
        let mut state = TextareaState::new(window, cx)
            .placeholder(placeholder.to_owned())
            .auto_grow(1, 8)
            .submit_on_enter(false);
        state.set_value(value.to_owned(), window, cx);
        state
    })
}
fn row(text: &str, reference: Option<RecordPin>, window: &mut Window, cx: &mut App) -> TextRow {
    TextRow {
        id: uuid::Uuid::new_v4().to_string(),
        reference,
        original: text.into(),
        editor: editor(text, "写下这一项要求", window, cx),
        removed: false,
    }
}
fn number(value: Option<u64>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}
fn duration(value: Option<u64>) -> String {
    value
        .map(|v| {
            if v % 1000 == 0 {
                (v / 1000).to_string()
            } else {
                format!("{}.{:03}", v / 1000, v % 1000)
            }
        })
        .unwrap_or_default()
}
fn parse_number(value: &str, name: &str) -> Result<Option<u64>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    value
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .map(Some)
        .ok_or_else(|| format!("{name}需填写正整数，或留空使用默认预算"))
}
fn parse_duration(value: &str) -> Result<Option<u64>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|v| v.is_ascii_digit()) {
        return Err("运行预算最多支持三位小数秒".into());
    }
    let ms = whole
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(1000))
        .and_then(|v| v.checked_add(format!("{fraction:0<3}").parse::<u64>().ok()?))
        .filter(|v| *v > 0)
        .ok_or("运行预算需填写正数秒")?;
    Ok(Some(ms))
}
fn lines(value: &str) -> Vec<String> {
    value
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
fn difference<T: Ord + Clone>(new: &[T], old: &[T]) -> Vec<T> {
    new.iter().filter(|v| !old.contains(v)).cloned().collect()
}
fn budget_change(value: Option<u64>, original: Option<u64>) -> BudgetAmendment {
    if value == original {
        BudgetAmendment::Keep
    } else {
        value.map_or(BudgetAmendment::Clear, BudgetAmendment::Set)
    }
}
fn text_change(
    reference: &Option<RecordPin>,
    original: &str,
    value: &str,
    removed: bool,
) -> Option<TextAmendment> {
    match reference {
        Some(reference) if removed => Some(TextAmendment::Remove {
            reference: reference.clone(),
        }),
        Some(reference) if value != original => Some(TextAmendment::Replace {
            reference: reference.clone(),
            text: value.into(),
        }),
        None if !removed && !value.trim().is_empty() => {
            Some(TextAmendment::Add { text: value.into() })
        }
        _ => None,
    }
}
impl WorkForm {
    pub(super) fn matches_target(&self, mode: Option<bool>, work: Option<WorkId>) -> bool {
        match (&self.mode, mode) {
            (FormMode::Create { related: None, .. }, None) => true,
            (FormMode::Amend { detail, .. }, Some(false))
            | (FormMode::Reopen { detail, .. }, Some(true)) => Some(detail.view.work_id) == work,
            _ => false,
        }
    }
    fn context_label(&self) -> String {
        match &self.mode {
            FormMode::Amend { detail, .. } | FormMode::Reopen { detail, .. } => format!(
                "{} · 工作版本 {}",
                detail.goal.text.chars().take(80).collect::<String>(),
                detail.view.revision
            ),
            FormMode::Create {
                related: Some(_), ..
            } => "关联工作草稿 · 已固定所选产物版本".into(),
            FormMode::Create { .. } => "新建工作草稿".into(),
        }
    }

    pub fn new(
        mode: FormMode,
        store_identity: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let empty = ResearchSpec {
            coding: None,
            goal: String::new(),
            requirements: vec![String::new()],
            constraints: Vec::new(),
            directories: Vec::new(),
            web_origins: Vec::new(),
            completion: CompletionPolicy::HumanReview,
            budget: WorkBudget::default(),
        };
        let spec = mode.original().unwrap_or(&empty);
        let pins = match &mode {
            FormMode::Amend { detail, .. } | FormMode::Reopen { detail, .. } => Some(detail),
            _ => None,
        };
        let this = Self {
            coding: spec.coding.is_some(),
            project_root: editor(
                &spec
                    .coding
                    .as_ref()
                    .map(|p| p.repository.display().to_string())
                    .unwrap_or_default(),
                "本地 Git 仓库的完整路径",
                window,
                cx,
            ),
            base: editor(
                spec.coding
                    .as_ref()
                    .map(|p| p.base.as_str())
                    .unwrap_or("HEAD"),
                "提交、分支或标签",
                window,
                cx,
            ),
            shell: spec.coding.as_ref().is_some_and(|p| p.shell),
            goal: editor(&spec.goal, "这项工作要达成什么", window, cx),
            requirements: spec
                .requirements
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    row(
                        text,
                        pins.and_then(|d| d.requirements.get(i))
                            .map(|t| t.pin.clone()),
                        window,
                        cx,
                    )
                })
                .collect(),
            constraints: spec
                .constraints
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    row(
                        text,
                        pins.and_then(|d| d.constraints.get(i))
                            .map(|t| t.pin.clone()),
                        window,
                        cx,
                    )
                })
                .collect(),
            directories: editor(
                &spec
                    .directories
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
                "每行一个允许读取的完整目录",
                window,
                cx,
            ),
            origins: editor(
                &spec.web_origins.join("\n"),
                "每行一个来源，例如 https://docs.rs",
                window,
                cx,
            ),
            calls: editor(&number(spec.budget.max_model_calls), "默认预算", window, cx),
            tokens: editor(&number(spec.budget.max_tokens), "默认预算", window, cx),
            seconds: editor(&duration(spec.budget.max_active_ms), "默认预算", window, cx),
            automatic: spec.completion == CompletionPolicy::OnDelivery,
            mode,
            store_identity,
            draft_key: uuid::Uuid::new_v4().to_string(),
            flight: None,
            error: None,
            receipt: None,
            busy: false,
            invalidated: false,
        };
        this
    }
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.goal.update(cx, |e, cx| e.focus(window, cx));
    }
    pub fn invalidate_binding(&mut self, cx: &mut Context<Self>) {
        self.invalidated = true;
        self.error = Some(
            "工作历史发生变化，草稿已保留。请先复制所需内容，再从当前工作重新打开表单。".into(),
        );
        cx.notify();
    }
    pub fn update_receipts(
        &mut self,
        operations: &[super::outbox::PendingOperation],
        cx: &mut Context<Self>,
    ) {
        if let Some((_, id)) = self.flight {
            if let Some(operation) = operations.iter().find(|o| o.request.operation() == id) {
                self.busy = operation.busy;
                self.receipt = Some(match &operation.outcome {
                    Some(WorkOperationStatus::Accepted { .. }) => {
                        "已受理。草稿保留，工作状态以当前详情为准。".into()
                    }
                    Some(WorkOperationStatus::Rejected { message }) => {
                        format!("未受理：{message}。请核对当前版本；此草稿不会自动重基。")
                    }
                    _ => operation.error.clone().unwrap_or_else(|| {
                        "正在查回受理结果；可在操作记录中继续查回或重试原请求。".into()
                    }),
                });
                cx.notify();
            }
        }
    }
    fn values(&self, cx: &App) -> Result<ResearchSpec, String> {
        let value = |e: &Entity<TextareaState>| e.read(cx).value().to_string();
        let goal = value(&self.goal);
        if goal.trim().is_empty() {
            return Err("请填写工作目标".into());
        }
        let requirements: Vec<_> = self
            .requirements
            .iter()
            .filter(|r| !r.removed)
            .map(|r| value(&r.editor))
            .collect();
        let constraints: Vec<_> = self
            .constraints
            .iter()
            .filter(|r| !r.removed)
            .map(|r| value(&r.editor))
            .collect();
        if requirements.is_empty()
            || requirements
                .iter()
                .chain(&constraints)
                .any(|r| r.trim().is_empty())
        {
            return Err("请填写各项要求，或移除不需要的空白项；至少保留一项交付要求".into());
        }
        let directories = lines(&value(&self.directories))
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        let web_origins = lines(&value(&self.origins));
        if !self.coding && directories.is_empty() && web_origins.is_empty() {
            return Err("请明确允许读取的目录或网站来源".into());
        }
        let coding = if self.coding {
            let repository = PathBuf::from(value(&self.project_root).trim());
            let base = value(&self.base).trim().to_owned();
            if !repository.is_absolute() || base.is_empty() {
                return Err("请填写仓库的完整路径和基线提交".into());
            }
            Some(CodingProject {
                repository,
                base,
                shell: self.shell,
            })
        } else {
            None
        };
        Ok(ResearchSpec {
            coding,
            goal,
            requirements,
            constraints,
            directories,
            web_origins,
            completion: if self.automatic {
                CompletionPolicy::OnDelivery
            } else {
                CompletionPolicy::HumanReview
            },
            budget: WorkBudget {
                max_model_calls: parse_number(&value(&self.calls), "调用预算")?,
                max_tokens: parse_number(&value(&self.tokens), "Token 预算")?,
                max_active_ms: parse_duration(&value(&self.seconds))?,
            },
        })
    }
    fn request(
        &self,
        operation_id: OperationId,
        resume: bool,
        cx: &App,
    ) -> Result<Submission, String> {
        let spec = self.values(cx)?;
        match &self.mode {
            FormMode::Create { related, pins } => Ok(Submission::Create(WorkCreateRequest {
                operation_id,
                spec,
                related_work: *related,
                related_artifacts: pins.clone(),
            })),
            FormMode::Reopen { detail, .. } => Ok(Submission::Command {
                work_id: detail.view.work_id,
                body: WorkCommandRequest {
                    operation_id,
                    expected_revision: detail.view.revision,
                    text: "重新开启该工作，按表单中的目标、交付要求、资料范围与预算启动新一轮。"
                        .into(),
                    action: WorkUserAction::Reopen { spec: Some(spec) },
                },
            }),
            FormMode::Amend { detail, original } => {
                let changes = |rows: &[TextRow]| {
                    rows.iter()
                        .filter_map(|r| {
                            text_change(
                                &r.reference,
                                &r.original,
                                &r.editor.read(cx).value(),
                                r.removed,
                            )
                        })
                        .collect()
                };
                let amendment = SpecAmendment {
                    shell: spec
                        .coding
                        .as_ref()
                        .zip(original.coding.as_ref())
                        .and_then(|(s, o)| (s.shell != o.shell).then_some(s.shell)),
                    base_spec_revision: detail.view.spec.revision,
                    goal: (spec.goal != original.goal).then_some(spec.goal),
                    requirements: changes(&self.requirements),
                    constraints: changes(&self.constraints),
                    add_directories: difference(&spec.directories, &original.directories),
                    remove_directories: difference(&original.directories, &spec.directories),
                    add_web_origins: difference(&spec.web_origins, &original.web_origins),
                    remove_web_origins: difference(&original.web_origins, &spec.web_origins),
                    completion: (spec.completion != original.completion).then_some(spec.completion),
                    max_model_calls: budget_change(
                        spec.budget.max_model_calls,
                        original.budget.max_model_calls,
                    ),
                    max_tokens: budget_change(spec.budget.max_tokens, original.budget.max_tokens),
                    max_active_ms: budget_change(
                        spec.budget.max_active_ms,
                        original.budget.max_active_ms,
                    ),
                };
                if amendment.shell.is_none()
                    && amendment.goal.is_none()
                    && amendment.requirements.is_empty()
                    && amendment.constraints.is_empty()
                    && amendment.add_directories.is_empty()
                    && amendment.remove_directories.is_empty()
                    && amendment.add_web_origins.is_empty()
                    && amendment.remove_web_origins.is_empty()
                    && amendment.completion.is_none()
                    && matches!(amendment.max_model_calls, BudgetAmendment::Keep)
                    && matches!(amendment.max_tokens, BudgetAmendment::Keep)
                    && matches!(amendment.max_active_ms, BudgetAmendment::Keep)
                {
                    return Err("尚未修改要求".into());
                }
                Ok(Submission::Command {
                    work_id: detail.view.work_id,
                    body: WorkCommandRequest {
                        operation_id,
                        expected_revision: detail.view.revision,
                        text: if resume {
                            "按表单中明确修改的内容更新要求，并继续工作。"
                        } else {
                            "按表单中明确修改的内容更新要求，保留其余约定与控制状态。"
                        }
                        .into(),
                        action: WorkUserAction::FollowUp {
                            amendment: Some(amendment),
                            purpose: InputPurpose::Instruction,
                            resume,
                            answer: None,
                        },
                    },
                })
            }
        }
    }
    fn submit(&mut self, resume: bool, cx: &mut Context<Self>) {
        if self.invalidated {
            return;
        }
        let id = self
            .flight
            .as_ref()
            .map_or_else(OperationId::new, |(_, id)| *id);
        match self.request(id, resume, cx) {
            Ok(mut request) => {
                // Compare the semantic body independently of the generated ID.
                let digest = request.semantic_key();
                let id = self
                    .flight
                    .as_ref()
                    .filter(|(old, _)| old == &digest)
                    .map_or_else(OperationId::new, |(_, id)| *id);
                request.set_operation(id);
                self.flight = Some((digest, id));
                self.error = None;
                cx.emit(FormEvent::Submit {
                    draft_key: self.draft_key.clone(),
                    store_identity: self.store_identity.clone(),
                    request,
                });
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }
    fn rows(&self, constraints: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = if constraints {
            &self.constraints
        } else {
            &self.requirements
        };
        v_flex()
            .gap_2()
            .children(rows.iter().filter(|r| !r.removed).map(|r| {
                let id = r.id.clone();
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Textarea::new(&r.editor)))
                    .child(
                        Button::new(format!("remove-{}", r.id))
                            .ghost()
                            .label("移除")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let rows = if constraints {
                                    &mut this.constraints
                                } else {
                                    &mut this.requirements
                                };
                                if let Some(row) = rows.iter_mut().find(|r| r.id == id) {
                                    row.removed = true;
                                }
                                cx.notify();
                            })),
                    )
            }))
            .child(
                Button::new(if constraints {
                    "add-constraint"
                } else {
                    "add-requirement"
                })
                .ghost()
                .label(if constraints {
                    "添加约束"
                } else {
                    "添加交付要求"
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    let row = row("", None, window, cx);
                    row.editor.update(cx, |e, cx| e.focus(window, cx));
                    let rows = if constraints {
                        &mut this.constraints
                    } else {
                        &mut this.requirements
                    };
                    rows.push(row);
                    cx.notify();
                })),
            )
    }
}
impl Focusable for WorkForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.goal.focus_handle(cx)
    }
}
fn field(label: &'static str, state: &Entity<TextareaState>) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(div().font_medium().child(label))
        .child(Textarea::new(state))
}
impl Render for WorkForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().size_full().min_w_0().text_sm()
            .child(h_flex().p_4().justify_between().border_b_1().border_color(cx.theme().border).child(div().text_lg().font_medium().child(self.mode.title())).child(Button::new("close-work-form").ghost().label("返回").on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Close)))))
            .child(div().id("work-form-scroll").flex_1().min_h_0().overflow_y_scrollbar().child(v_flex().p_4().gap_5()
                .when(matches!(self.mode, FormMode::Create { related: Some(_), .. }), |el| el.child(div().text_color(cx.theme().muted_foreground).child("已引用所选的确切交付产物。请为新工作填写独立目标、交付要求与资料授权。")))
                .when(!matches!(self.mode, FormMode::Create { .. }), |el| el.child(div().text_color(cx.theme().muted_foreground).child("草稿依据打开时的版本。工作更新不会覆盖此处编辑；提交时版本冲突会明确返回。")))
                .child(div().font_medium().child(self.context_label()))
                .when(matches!(self.mode,FormMode::Create{..}),|el|el.child(Checkbox::new("coding-mode").label("创建编码工作").checked(self.coding).on_click(cx.listener(|this,checked,_,cx|{this.coding=*checked;cx.notify();}))))
                .when(self.coding,|el|el
                    .when(matches!(self.mode,FormMode::Create{..}),|el|el.child(field("受信任的仓库", &self.project_root)).child(field("工作副本的基线（仅含已提交内容）",&self.base)))
                    .child(div().child("允许修改此工作的独立副本。"))
                    .child(Checkbox::new("allow-work-shell").label("允许执行宿主命令（可访问工作目录外的文件与网络）").checked(self.shell).on_click(cx.listener(|this,checked,_,cx|{this.shell=*checked;cx.notify();}))))
                .child(field("目标", &self.goal))
                .child(v_flex().gap_2().child(div().font_medium().child("交付要求")).child(self.rows(false, cx)))
                .child(v_flex().gap_2().child(div().font_medium().child("约束",)).child(self.rows(true, cx)))
                .child(field("允许读取的目录", &self.directories)).child(field("允许访问的网站来源", &self.origins))
                .child(Checkbox::new("completion-policy").label("正式交付后自动完成").checked(self.automatic).on_click(cx.listener(|this, checked, _, cx| { this.automatic = *checked; cx.notify(); })))
                .child(div().text_color(cx.theme().muted_foreground).child("未勾选时，交付后等待你审阅并明确验收。"))
                .child(v_flex().gap_3().child(div().font_medium().child("累计预算（留空使用默认值）")).child(field("模型调用次数", &self.calls)).child(field("Token 数", &self.tokens)).child(field("运行时间（秒）", &self.seconds)))))
            .child(v_flex().p_4().gap_2().border_t_1().border_color(cx.theme().border)
                .when_some(self.error.clone(), |el, text| el.child(div().text_color(cx.theme().danger).child(text)))
                .when_some(self.receipt.clone(), |el, text| el.child(div().child(text)))
                .when(matches!(self.mode, FormMode::Amend { .. }), |row| row.child(Button::new("amend-and-continue").label("修改并继续").disabled(self.busy || self.invalidated).on_click(cx.listener(|this, _, _, cx| this.submit(true, cx)))))
                .child(Button::new("submit-work-form").primary().label(self.mode.title()).disabled(self.busy || self.invalidated).on_click(cx.listener(|this, _, _, cx| this.submit(false, cx)))))
    }
}
