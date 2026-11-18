//! Work drafts retain the opening agreement and its pins across navigation.
//! Native inputs edit the draft directly. Remote receipts update only its footer.
use super::outbox::Submission;
use crate::work::*;
use miumiu_core::WorkId;
use miumiu_ui as ui;
use mmdb::{context::RecordPin, native_memory::OperationId};
use nsh_core::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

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
    reference: Option<RecordPin>,
    original: String,
    value: String,
    removed: bool,
}
struct Draft {
    mode: FormMode,
    store_identity: String,
    draft_key: String,
    goal: String,
    requirements: Vec<TextRow>,
    constraints: Vec<TextRow>,
    coding: bool,
    project_root: String,
    base: String,
    shell: bool,
    directories: String,
    harness: String,
    checkout: String,
    personal: bool,
    goal_session: String,
    plan: String,
    rounds: String,
    first_at: String,
    interval: String,
    catch_up: bool,
    origins: String,
    calls: String,
    tokens: String,
    seconds: String,
    automatic: bool,
    flight: Option<(String, OperationId)>,
    error: Option<String>,
    receipt: Option<String>,
    busy: bool,
    invalidated: bool,
}
impl TextRow {
    fn new(text: &str, reference: Option<RecordPin>) -> Self {
        Self {
            reference,
            original: text.into(),
            value: text.into(),
            removed: false,
        }
    }
}

#[derive(Clone, Default, PartialEq)]
struct Feedback {
    receipt: Option<String>,
    error: Option<String>,
    disabled: bool,
}

pub(super) struct WorkForm {
    draft: RefCell<Draft>,
    // The visible mount, if any. Drafts outlive their mounted NSH elements.
    mounted: Cell<Option<Signal<Feedback>>>,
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
impl Draft {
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

    pub fn new(mode: FormMode, store_identity: String) -> Self {
        let empty = ResearchSpec {
            personal_goal: None,
            harness: Default::default(),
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
        Self {
            personal: spec.personal_goal.is_some(),
            goal_session: spec
                .personal_goal
                .as_ref()
                .map(|p| p.session.clone())
                .unwrap_or_default(),
            plan: spec
                .personal_goal
                .as_ref()
                .map(|p| p.plan.clone())
                .unwrap_or_default(),
            rounds: spec
                .personal_goal
                .as_ref()
                .map(|p| p.max_rounds.to_string())
                .unwrap_or_default(),
            first_at: spec
                .personal_goal
                .as_ref()
                .and_then(|p| p.schedule.as_ref())
                .map(|s| s.first_at.to_rfc3339())
                .unwrap_or_default(),
            interval: spec
                .personal_goal
                .as_ref()
                .and_then(|p| p.schedule.as_ref())
                .and_then(|s| s.interval_seconds)
                .map(|n| n.to_string())
                .unwrap_or_default(),
            catch_up: spec
                .personal_goal
                .as_ref()
                .and_then(|p| p.schedule.as_ref())
                .is_some_and(|s| s.missed == MissedTrigger::Latest),
            harness: spec.harness.fixed.clone().unwrap_or_default(),
            checkout: spec
                .harness
                .workspace
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            coding: spec.coding.is_some(),
            project_root: spec
                .coding
                .as_ref()
                .map(|p| p.repository.display().to_string())
                .unwrap_or_default(),
            base: spec
                .coding
                .as_ref()
                .map(|p| p.base.clone())
                .unwrap_or_else(|| "HEAD".into()),
            shell: spec.coding.as_ref().is_some_and(|p| p.shell),
            goal: spec.goal.clone(),
            requirements: spec
                .requirements
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    TextRow::new(
                        text,
                        pins.and_then(|d| d.requirements.get(i))
                            .map(|t| t.pin.clone()),
                    )
                })
                .collect(),
            constraints: spec
                .constraints
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    TextRow::new(
                        text,
                        pins.and_then(|d| d.constraints.get(i))
                            .map(|t| t.pin.clone()),
                    )
                })
                .collect(),
            directories: spec
                .directories
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            origins: spec.web_origins.join("\n"),
            calls: number(spec.budget.max_model_calls),
            tokens: number(spec.budget.max_tokens),
            seconds: duration(spec.budget.max_active_ms),
            automatic: spec.completion == CompletionPolicy::OnDelivery,
            mode,
            store_identity,
            draft_key: uuid::Uuid::new_v4().to_string(),
            flight: None,
            error: None,
            receipt: None,
            busy: false,
            invalidated: false,
        }
    }
    fn invalidate_binding(&mut self) {
        self.invalidated = true;
        self.error = Some(
            "工作历史发生变化，草稿已保留。请先复制所需内容，再从当前工作重新打开表单。".into(),
        );
    }
    pub fn update_receipts(&mut self, operations: &[super::outbox::PendingOperation]) {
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
            }
        }
    }
    fn values(&self) -> Result<ResearchSpec, String> {
        let goal = self.goal.clone();
        if goal.trim().is_empty() {
            return Err("请填写工作目标".into());
        }
        let requirements: Vec<_> = self
            .requirements
            .iter()
            .filter(|r| !r.removed)
            .map(|r| r.value.clone())
            .collect();
        let constraints: Vec<_> = self
            .constraints
            .iter()
            .filter(|r| !r.removed)
            .map(|r| r.value.clone())
            .collect();
        if requirements.is_empty()
            || requirements
                .iter()
                .chain(&constraints)
                .any(|r| r.trim().is_empty())
        {
            return Err("请填写各项要求，或移除不需要的空白项；至少保留一项交付要求".into());
        }
        let directories = lines(&self.directories)
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        let web_origins = lines(&self.origins);
        if !self.coding && directories.is_empty() && web_origins.is_empty() {
            return Err("请明确允许读取的目录或网站来源".into());
        }
        let coding = if self.coding {
            let repository = PathBuf::from(self.project_root.trim());
            let base = self.base.trim().to_owned();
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
        let harness = self
            .mode
            .original()
            .map(|s| s.harness.clone())
            .unwrap_or_else(|| {
                let fixed = self.harness.trim();
                let root = self.checkout.trim();
                crate::harness::HarnessSelection {
                    fixed: (!fixed.is_empty()).then(|| fixed.to_owned()),
                    workspace: (!root.is_empty()).then(|| PathBuf::from(root)),
                    read_only: !root.is_empty(),
                    ..Default::default()
                }
            });
        let personal_goal = if self.personal {
            let plan = self.plan.trim();
            let session = self.goal_session.trim();
            let rounds = parse_number(&self.rounds, "轮次额度")?
                .filter(|n| *n > 0)
                .ok_or("请填写正数轮次额度")?;
            if session.is_empty() || plan.is_empty() {
                return Err("请填写会话标识和目标计划".into());
            }
            let schedule = if self.first_at.trim().is_empty() {
                if !self.interval.trim().is_empty() {
                    return Err("重复触发需要填写首次时间".into());
                }
                None
            } else {
                let first_at = chrono::DateTime::parse_from_rfc3339(self.first_at.trim())
                    .map_err(|_| "请填写含时区的 RFC 3339 时间")?;
                let interval_seconds = parse_number(&self.interval, "重复间隔")?
                    .map(|n| {
                        u32::try_from(n)
                            .ok()
                            .filter(|v| *v > 0)
                            .ok_or("重复间隔必须是正整数秒")
                    })
                    .transpose()?;
                Some(GoalSchedule {
                    first_at,
                    interval_seconds,
                    missed: if self.catch_up {
                        MissedTrigger::Latest
                    } else {
                        MissedTrigger::Skip
                    },
                })
            };
            Some(GoalPlanInput {
                session: session.into(),
                plan: plan.into(),
                max_rounds: rounds,
                schedule,
            })
        } else {
            None
        };
        Ok(ResearchSpec {
            personal_goal,
            harness,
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
                max_model_calls: parse_number(&self.calls, "调用预算")?,
                max_tokens: parse_number(&self.tokens, "Token 预算")?,
                max_active_ms: parse_duration(&self.seconds)?,
            },
        })
    }
    fn request(&self, operation_id: OperationId, resume: bool) -> Result<Submission, String> {
        let spec = self.values()?;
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
                        .filter_map(|r| text_change(&r.reference, &r.original, &r.value, r.removed))
                        .collect()
                };
                let amendment = SpecAmendment {
                    personal_goal: (spec.personal_goal != original.personal_goal)
                        .then_some(spec.personal_goal)
                        .flatten(),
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
                if amendment.personal_goal.is_none()
                    && amendment.shell.is_none()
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
    fn submit(&mut self, resume: bool) -> Option<FormEvent> {
        if self.invalidated || self.busy {
            return None;
        }
        let mut request = match self.request(OperationId::new(), resume) {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error);
                return None;
            }
        };
        let digest = request.semantic_key();
        if let Some((prior, id)) = &self.flight {
            if prior == &digest {
                request.set_operation(*id);
            }
        }
        self.flight = Some((digest, request.operation()));
        self.error = None;
        self.receipt = None;
        Some(FormEvent::Submit {
            draft_key: self.draft_key.clone(),
            store_identity: self.store_identity.clone(),
            request,
        })
    }

    fn feedback(&self) -> Feedback {
        Feedback {
            receipt: self.receipt.clone(),
            error: self.error.clone(),
            disabled: self.busy || self.invalidated,
        }
    }
}

impl WorkForm {
    pub(super) fn draft_key(&self) -> String {
        self.draft.borrow().draft_key.clone()
    }

    pub fn new(mode: FormMode, store_identity: String) -> Self {
        Self {
            draft: RefCell::new(Draft::new(mode, store_identity)),
            mounted: Cell::default(),
        }
    }

    pub fn matches_target(&self, mode: Option<bool>, work: Option<WorkId>) -> bool {
        self.draft.borrow().matches_target(mode, work)
    }

    fn refresh_footer(&self) {
        if let Some(visible) = self.mounted.get() {
            visible.set(self.draft.borrow().feedback());
        }
    }

    pub fn invalidate_binding(&self) {
        self.draft.borrow_mut().invalidate_binding();
        self.refresh_footer();
    }

    pub fn update_receipts(&self, operations: &[super::outbox::PendingOperation]) {
        self.draft.borrow_mut().update_receipts(operations);
        self.refresh_footer();
    }

    fn input(
        self: &Rc<Self>,
        hint: &'static str,
        multiline: bool,
        field: impl Fn(&mut Draft) -> &mut String + 'static,
    ) -> Input {
        let value = field(&mut self.draft.borrow_mut()).clone();
        let form = self.clone();
        let editor = if multiline {
            ui::form::multiline(hint)
        } else {
            ui::input(hint)
        };
        editor.default_value(value).on_change(move |value: &str| {
            value.clone_into(field(&mut form.draft.borrow_mut()));
        })
    }

    fn field(
        self: &Rc<Self>,
        label: &'static str,
        hint: &'static str,
        multiline: bool,
        field: impl Fn(&mut Draft) -> &mut String + 'static,
    ) -> View {
        ui::form::field(label, self.input(hint, multiline, field))
    }

    fn checkbox(
        self: &Rc<Self>,
        label: &'static str,
        field: fn(&mut Draft) -> &mut bool,
    ) -> AnyElement {
        let checked = signal(*field(&mut self.draft.borrow_mut()));
        let form = self.clone();
        ui::form::checkbox(label, checked, move |value| {
            *field(&mut form.draft.borrow_mut()) = value;
        })
        .into_element()
    }

    fn rows(
        self: &Rc<Self>,
        label: &'static str,
        add: &'static str,
        field: fn(&mut Draft) -> &mut Vec<TextRow>,
    ) -> View {
        // Indices are permanent for this draft. A removed row keeps its source
        // pin for the eventual amendment, and every surviving editor stays mounted.
        let indices = signal(
            field(&mut self.draft.borrow_mut())
                .iter()
                .enumerate()
                .filter_map(|(ix, row)| (!row.removed).then_some(ix))
                .collect::<Vec<_>>(),
        );
        let form = self.clone();
        let rows = each(
            indices,
            |ix| *ix,
            move |ix, _| {
                let ix = ix.get_untracked();
                let remove = form.clone();
                ui::form::row_editor(
                    form.input("写下这一项要求", true, move |draft| {
                        &mut field(draft)[ix].value
                    }),
                    move || {
                        field(&mut remove.draft.borrow_mut())[ix].removed = true;
                        indices.update(|rows| rows.retain(|&row| row != ix));
                    },
                )
            },
        );
        let form = self.clone();
        ui::column()
            .child(ui::label(label))
            .child(rows)
            .child(ui::button(add, move || {
                let ix = {
                    let mut draft = form.draft.borrow_mut();
                    let rows = field(&mut draft);
                    rows.push(TextRow::new("", None));
                    rows.len() - 1
                };
                indices.update(|rows| rows.push(ix));
            }))
    }

    pub fn render(self: &Rc<Self>, on_event: impl Fn(FormEvent) + 'static) -> AnyElement {
        let form = self.clone();
        let feedback = signal(self.draft.borrow().feedback());
        self.mounted.set(Some(feedback));
        cleanup(move || {
            if form.mounted.get() == Some(feedback) {
                form.mounted.set(None);
            }
        });
        let (title, context, create, amend, related, coding) = {
            let draft = self.draft.borrow();
            (
                draft.mode.title(),
                draft.context_label(),
                matches!(draft.mode, FormMode::Create { .. }),
                matches!(draft.mode, FormMode::Amend { .. }),
                matches!(
                    draft.mode,
                    FormMode::Create {
                        related: Some(_),
                        ..
                    }
                ),
                signal(draft.coding),
            )
        };
        let notify = Rc::new(on_event);
        let close = notify.clone();
        let submit = |label, resume| {
            let form = self.clone();
            let notify = notify.clone();
            ui::button(label, move || {
                let event = form.draft.borrow_mut().submit(resume);
                form.refresh_footer();
                if let Some(event) = event {
                    notify(event);
                }
            })
            .disabled(Prop::bind(move || feedback.get().disabled))
        };
        let personal = signal(self.draft.borrow().personal);
        let set_personal = self.clone();
        let goal_form = self.clone();
        let goal_fields = when(personal, move || {
            ui::column()
                .child(goal_form.field("所属会话", "会话标识", false, |d| {
                    &mut d.goal_session
                }))
                .child(goal_form.field(
                    "待审阅计划",
                    "批准后按此计划推进工作",
                    true,
                    |d| &mut d.plan,
                ))
                .child(goal_form.field("自主执行轮次额度", "正整数", false, |d| {
                    &mut d.rounds
                }))
                .child(goal_form.field(
                    "首次触发时间",
                    "可选，如 2030-05-01T09:00:00+08:00",
                    false,
                    |d| &mut d.first_at,
                ))
                .child(goal_form.field(
                    "重复间隔（秒）",
                    "留空只触发一次",
                    false,
                    |d| &mut d.interval,
                ))
                .child(goal_form.checkbox("错过时补送最近一次", |d| &mut d.catch_up))
        });
        let mode = self.clone();
        let project = self.clone();
        let options = when(coding, move || {
            ui::column()
                .child(create.then(|| {
                    project.field(
                        "受信任的仓库",
                        "本地 Git 仓库的完整路径",
                        false,
                        |d| &mut d.project_root,
                    )
                }))
                .child(create.then(|| {
                    project.field(
                        "工作副本的基线（仅含已提交内容）",
                        "提交、分支或标签",
                        false,
                        |d| &mut d.base,
                    )
                }))
                .child(ui::muted("允许修改此工作的独立副本。"))
                .child(project.checkbox(
                    "允许执行宿主命令（可访问工作目录外的文件与网络）",
                    |d| &mut d.shell,
                ))
        });
        ui::page()
            .child(ui::toolbar().child(ui::title(title)).child(ui::button("返回", move || close(FormEvent::Close))))
            .child(ui::scroller().child(ui::inset()
                .child(ui::label(context))
                .child(related.then(|| ui::muted("已引用所选的确切交付产物。请填写新工作的目标、交付要求与资料授权。")))
                .child((!create).then(|| ui::muted("草稿以打开时的工作版本为准。提交时会核对版本。")))
                .child(create.then(|| ui::form::checkbox("创建编码工作", coding, move |value| mode.draft.borrow_mut().coding = value)))
                .child(options)
                .child((create || !self.draft.borrow().personal).then(||ui::form::checkbox("设为会话目标",personal,move |v|set_personal.draft.borrow_mut().personal=v)))
                .child(goal_fields)
                .child(create.then(|| self.field("固定执行器", "builtin、codex、claude-code，留空自动选择", false, |d| &mut d.harness)))
                .child(create.then(|| self.field("只读审查的 checkout", "填写已授权读取的目录，或留空", false, |d| &mut d.checkout)))
                .child(ui::form::field("目标", self.input("这项工作要达成什么", true, |d| &mut d.goal).auto_focus(true)))
                .child(self.rows("交付要求", "添加交付要求", |d| &mut d.requirements))
                .child(self.rows("约束", "添加约束", |d| &mut d.constraints))
                .child(self.field("允许读取的目录", "每行一个目录的完整路径", true, |d| &mut d.directories))
                .child(self.field("允许访问的网站来源", "每行一个来源，例如 https://docs.rs", true, |d| &mut d.origins))
                .child(self.checkbox("正式交付后自动完成", |d| &mut d.automatic))
                .child(ui::muted("未勾选时，交付后等待你审阅并明确验收。"))
                .child(ui::label("累计预算（留空使用默认值）"))
                .child(self.field("模型调用次数", "默认预算", false, |d| &mut d.calls))
                .child(self.field("Token 数", "默认预算", false, |d| &mut d.tokens))
                .child(self.field("运行时间（秒）", "默认预算", false, |d| &mut d.seconds))))
            .child(dynamic(move || {
                let status = feedback.get();
                ui::column().child(status.error.map(ui::error)).child(status.receipt.map(ui::muted))
            }))
            .child(ui::toolbar().child(amend.then(|| submit("修改并继续", true))).child(submit(title, false)))
            .into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise a remount of the same draft, as happens when navigating between
    // the work list and the form. The daemon still owns admission.
    #[component]
    fn RetainedForm() -> impl IntoElement {
        let form = Rc::new(WorkForm::new(
            FormMode::Create {
                related: None,
                pins: vec![],
            },
            "test-store".into(),
        ));
        let visible = signal(true);
        let submitted = signal(String::new());
        ui::page()
            .child(
                when(visible, move || {
                    form.render(move |event| match event {
                        FormEvent::Close => visible.set(false),
                        FormEvent::Submit {
                            request: Submission::Create(body),
                            ..
                        } => {
                            submitted.set(format!(
                                "{} · {}",
                                body.spec.goal,
                                body.spec.requirements.join("、")
                            ));
                        }
                        _ => unreachable!(),
                    })
                })
                .otherwise(move || ui::button("打开草稿", move || visible.set(true))),
            )
            .child(text(move || submitted.get()))
    }

    #[test]
    fn headless_work_form_keeps_edited_rows_across_back_and_reopen() {
        let config = nsh_engine::EngineConfig {
            viewport: size(px(900.), px(900.)),
            ..nsh_engine::EngineConfig::new(nsh_core::element::Root::of::<RetainedForm>())
        };
        let mut app = nsh_testing::Headless::start(config).unwrap();
        app.first_render().unwrap();
        app.type_text("label:目标", "审阅").unwrap();
        app.type_text("label:写下这一项要求", "初稿").unwrap();
        app.press("添加交付要求").unwrap();
        app.type_text("label:写下这一项要求 >> nth=1", "复核")
            .unwrap();
        app.press("label:移除 >> nth=0").unwrap();
        app.type_text("label:允许读取的目录", "/tmp").unwrap();
        app.press("返回").unwrap();
        app.press("打开草稿").unwrap();
        app.press("label:创建工作").unwrap();
        app.wait_for("审阅 · 复核").unwrap();
    }

    #[test]
    fn a_retained_form_retries_the_same_submission_until_edited_or_invalidated() {
        let form = WorkForm::new(
            FormMode::Create {
                related: None,
                pins: vec![],
            },
            "first-store".into(),
        );
        {
            let mut draft = form.draft.borrow_mut();
            draft.goal = "审阅本地资料".into();
            draft.directories = "/tmp".into();
            draft.requirements[0].value = "一份报告".into();
            draft.seconds = "0.125".into();
        }
        let submit = || {
            let Some(FormEvent::Submit {
                store_identity,
                request: Submission::Create(req),
                ..
            }) = form.draft.borrow_mut().submit(false)
            else {
                panic!("expected a valid create request")
            };
            assert_eq!(store_identity, "first-store");
            assert_eq!(req.spec.budget.max_active_ms, Some(125));
            req.operation_id
        };
        let first = submit();
        assert_eq!(first, submit());
        form.draft.borrow_mut().requirements[0]
            .value
            .push_str("和出处");
        assert_ne!(first, submit());
        form.invalidate_binding();
        assert!(form.draft.borrow_mut().submit(false).is_none());
        assert_eq!(form.draft.borrow().requirements[0].value, "一份报告和出处");
    }
}
