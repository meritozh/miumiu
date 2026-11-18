//! Work and inbox presentation. Each action retains the source revision or pin it displays.
use super::super::Section;
use super::{
    client::WorkCommand,
    labels, list,
    outbox::Submission,
    state::{HistoryPage, RecordKind},
    view::{Controller, ReviewRecord, Tab, WorkWorkspace},
};
use crate::work::*;
use miumiu_core::WorkId;
use miumiu_ui as ui;
use mmdb::context::RecordPin;
use nsh_core::prelude::*;
use std::sync::Arc;

pub(super) fn surface(c: Controller) -> AnyElement {
    let toast_id = computed(move || {
        c.revision.get();
        c.model.with(|w| w.toast.as_ref().map(|(n, _)| n.id))
    });
    let toast = move || {
        dynamic(move || {
            let id = toast_id.get()?;
            let (notice, binding, title) = c.model.with(|w| {
                let (n, b) = w.toast.clone()?;
                let title = w
                    .state
                    .notifications
                    .as_ref()
                    .and_then(|p| p.goals.get(&n.work_id))
                    .cloned()
                    .unwrap_or_else(|| "工作有新进展".into());
                Some((n, b, title))
            })?;
            set_timeout(std::time::Duration::from_secs(8), move || {
                c.update(|w| {
                    if w.toast.as_ref().is_some_and(|(n, _)| n.id == id) {
                        w.toast = None
                    }
                })
            });
            Some(ui::work::notice(
                title,
                labels::notification(&notice),
                move || c.notice(notice.clone(), binding.clone()),
                move || c.update(|w| w.toast = None),
            ))
        })
    };
    dynamic(move || {
        if c.section.get() == Section::Chat {
            return vec![toast()];
        }
        let active_section = c.section.get_untracked();
        let narrow = computed(|| window().width < px(868.));
        let single = computed(move || {
            c.revision.get();
            c.model.with(|w| w.narrow_detail || w.form_visible)
        });
        let reason = computed(move || {
            c.revision.get();
            c.model.with(|w| w.state.unavailable_reason.clone())
        });
        let content = dynamic(move || {
            if let Some(reason) = reason.get() {
                return ui::scroller()
                    .child(
                        ui::inset()
                            .child(ui::title("工作尚未启用"))
                            .child(ui::markdown(reason)),
                    )
                    .into_element();
            }
            if active_section == Section::Notifications {
                return list::list(c, true);
            }
            if narrow.get() {
                if single.get() {
                    return review(c, true);
                }
                return list::list(c, false);
            }
            ui::work::split(list::list(c, false), review(c, false))
        });
        let status = c.region(move |w| {
            let mut status = ui::column();
            if let Some(error) = w.error.as_ref().or(w.state.error.as_ref()) {
                status = status.child(ui::error(error));
            }
            if !w.state.connected {
                status = status.child(ui::muted(if w.state.available {
                    "工作连接已断开，正在恢复。"
                } else {
                    "正在连接工作服务…"
                }));
            }
            if w.state.identity_changed {
                status = status.child(
                    ui::toolbar()
                        .child(ui::label("工作历史发生变化，请核对当前列表。"))
                        .child(ui::button("已核对当前存储", move || {
                            c.send(WorkCommand::AcknowledgeStore)
                        })),
                );
            }
            status.into_element()
        });
        vec![
            toast(),
            ui::page().child(status).child(content).into_element(),
        ]
    })
}

fn review(c: Controller, narrow: bool) -> AnyElement {
    let key = computed(move || {
        c.revision.get();
        c.model.with(|w| {
            (
                w.form
                    .as_ref()
                    .filter(|_| w.form_visible)
                    .map(|form| form.draft_key()),
                w.seen.as_ref().map(|d| d.view.work_id),
            )
        })
    });
    dynamic(move || {
        let (form_key, id) = key.get();
        if let Some(form_key) = form_key {
            if let Some(form) = c.model.with(|w| w.form.clone()) {
                let key = form_key.clone();
                let form = form.render(move |event| c.form_event(&key, event));
                return ui::page()
                    .child(form)
                    .child(ui::button("放弃保留的草稿", move || {
                        c.update(|w| {
                            if w.has_visible_form(&form_key) {
                                w.leave_form(true);
                            }
                        })
                    }))
                    .into_element();
            }
        }
        let mut page = ui::page();
        if narrow {
            page = page.child(ui::toolbar().child(ui::button("返回工作列表", move || {
                c.update(|w| {
                    w.narrow_detail = false;
                    w.leave_form(false);
                })
            })));
        }
        let Some(id) = id else {
            return page
                .child(c.region(move |w| {
                    ui::inset()
                        .child(ui::muted(if w.state.selected.is_some() {
                            "正在读取工作详情…"
                        } else {
                            "从列表选择工作，或创建一项新工作。"
                        }))
                        .child(operations(c, w))
                        .into_element()
                }))
                .into_element();
        };
        page = page.child(c.region(move |w| header(c, w)));
        let tab = computed(move || {
            c.revision.get();
            c.model.with(|w| w.tab)
        });
        let content = dynamic(move || match tab.get() {
            Tab::Overview => {
                let editor = c.model.with(|w| w.drafts.get(&id).cloned()).map(|value| {
                    ui::work::editor(value, move |value| {
                        c.model.with(|w| {
                            if let Some(d) = w.drafts.get_mut(&id) {
                                value.clone_into(d);
                            }
                        })
                    })
                });
                ui::column()
                    .child(c.region(move |w| overview(c, w)))
                    .child(editor)
                    .child(c.region(move |w| {
                        let mut bar = ui::toolbar().child(action(c, w, WorkActionKind::Append));
                        if w.attention.is_some() {
                            bar = bar
                                .child(action(c, w, WorkActionKind::Answer))
                                .child(action(c, w, WorkActionKind::AnswerAndResume));
                        }
                        bar.into_element()
                    }))
                    .child(c.region(move |w| body(c, w)))
                    .into_element()
            }
            Tab::Delivery => c.region(move |w| delivery(c, w)),
            Tab::Records => c.region(move |w| records(c, w, id)),
        });
        page.child(
            ui::scroller().child(ui::inset().child(content).child(c.region(move |w| {
                let mut extras = ui::column().child(operations(c, w)).child(ui::button(
                    if w.technical {
                        "收起技术详情"
                    } else {
                        "技术详情"
                    },
                    move || c.update(|w| w.technical = !w.technical),
                ));
                if w.technical {
                    if let Some(d) = &w.seen {
                        extras = extras.child(
                            ui::label(serde_json::to_string_pretty(&d.view).unwrap_or_default())
                                .selectable(true),
                        );
                    }
                }
                extras.into_element()
            }))),
        )
        .into_element()
    })
}

fn header(c: Controller, w: &WorkWorkspace) -> AnyElement {
    let Some(d) = &w.seen else {
        return view().into_element();
    };
    let latest = w
        .state
        .detail(d.view.work_id)
        .filter(|s| s.view.revision > d.view.revision);
    let mut header = ui::inset()
        .child(ui::title(&d.goal.text))
        .child(ui::muted(format!(
            "{}{} · 第 {} 轮 · 要求版本 {}",
            labels::phase(d.view.phase),
            if d.view.stop_requested {
                " · 正在停止"
            } else {
                ""
            },
            d.view.cycle_no,
            d.view.spec.revision
        )));
    if let Some(new) = latest {
        header = header.child(
            ui::row()
                .child(ui::label(format!(
                    "当前显示版本 {}，最新版本 {}。",
                    d.view.revision, new.view.revision
                )))
                .child(ui::button("查看最新版本", move || {
                    c.update(|w| w.current_version())
                })),
        );
    }
    let mut controls = ui::toolbar().child(action(c, w, WorkActionKind::Amend));
    if let (Some(goal), Some(plan)) = (&d.view.personal_goal, &d.plan) {
        let review = match goal.review {
            PlanReview::Approved => "已批准",
            PlanReview::Pending => "待审阅",
            PlanReview::ChangesRequested => "待修改",
        };
        header = header
            .child(ui::label(format!(
                "计划 · {review} · 已用 {}/{} 轮",
                goal.rounds_used, goal.max_rounds
            )))
            .child(ui::label(&plan.text));
        if let Some(due) = goal.next_trigger_ms {
            header = header.child(ui::muted(format!("下次触发 · {}", labels::time(due))));
        }
        if d.view.outcome.is_none() {
            controls = controls
                .child(action(c, w, WorkActionKind::ApprovePlan))
                .child(action(c, w, WorkActionKind::RequestPlanChanges));
        }
    }
    for (show, kind) in [
        (d.view.pause.is_some(), WorkActionKind::Resume),
        (
            d.view.pause.is_none() && d.view.outcome.is_none(),
            WorkActionKind::Pause,
        ),
        (!d.view.recovery.is_empty(), WorkActionKind::Retry),
        (d.view.outcome.is_none(), WorkActionKind::Cancel),
        (d.view.outcome.is_some(), WorkActionKind::Reopen),
    ] {
        if show {
            controls = controls.child(action(c, w, kind));
        }
    }
    header
        .child(controls)
        .child(ui::work::tabs(
            [
                (Tab::Overview, "概览"),
                (Tab::Delivery, "交付"),
                (Tab::Records, "记录"),
            ],
            w.tab,
            move |tab| c.update(|w| w.open_tab(tab)),
        ))
        .into_element()
}

fn action(c: Controller, w: &WorkWorkspace, kind: WorkActionKind) -> AnyElement {
    let hint = w
        .seen
        .as_ref()
        .and_then(|d| d.actions.iter().find(|a| a.action == kind));
    let expected = w.review_target(kind);
    let enabled = expected.is_some()
        && w.state.connected
        && !w.state.identity_changed
        && hint.is_some_and(|a| a.available);
    let b = ui::button(labels::action(kind), move || {
        if let Some(expected) = &expected {
            c.update(|w| w.action(kind, expected, c));
        }
    })
    .disabled(!enabled);
    if let Some(reason) = hint.and_then(|h| h.reason.clone()) {
        return ui::work::hint(b, reason);
    }
    b.into_element()
}
fn read(
    c: Controller,
    pin: RecordPin,
    title: impl Into<String>,
    label: impl Into<String>,
) -> AnyElement {
    let title = title.into();
    ui::button(label, move || {
        c.update(|w| w.read_body(pin.clone(), title.clone()))
    })
    .into_element()
}

fn content_text(c: Controller, title: &'static str, value: &WorkText) -> AnyElement {
    let mut row = ui::column().child(ui::muted(title)).child(
        ui::label(
            value
                .unavailable
                .as_ref()
                .map_or_else(|| value.text.clone(), |e| format!("原文不可用：{e}")),
        )
        .selectable(true),
    );
    if value.next_offset.is_some() {
        row = row.child(read(c, value.pin.clone(), title, "读取完整原文"));
    }
    row.into_element()
}

fn overview(c: Controller, w: &WorkWorkspace) -> AnyElement {
    let Some(d) = w.seen.as_ref() else {
        return view().into_element();
    };
    let mut out = ui::column()
        .child(content_text(c, "目标", &d.goal))
        .child(
            d.requirements
                .iter()
                .map(|v| content_text(c, "交付要求", v)),
        )
        .child(d.constraints.iter().map(|v| content_text(c, "约束", v)));
    for child in &d.children {
        let mode = match child.mode {
            WorkOrchestration::Graph => "工作图",
            WorkOrchestration::Delegate => "委派",
        };
        out = out.child(ui::label(format!(
            "{mode} · {} · {:?} {}",
            child.run_id,
            child.status,
            child.attempt.as_deref().unwrap_or_default()
        )));
        if child.status == crate::runtime::graph::GraphRunStatus::EffectUnknown
            && d.view.active_run.is_none()
        {
            if let Some(attempt) = &child.attempt {
                let decision = ChildDecision {
                    run_id: child.run_id.clone(),
                    plan_revision: child.plan_revision,
                    execution_id: attempt.clone(),
                    reason: crate::runtime::graph::model::GraphSuspensionReason::EffectUnknown,
                };
                let mut bar = ui::toolbar();
                for (label, observation) in [
                    ("已全部发生", ChildEffectObservation::Occurred),
                    ("仅部分发生", ChildEffectObservation::Partial),
                    ("未发生", ChildEffectObservation::Absent),
                ] {
                    let d = Arc::clone(d);
                    let decision = decision.clone();
                    bar = bar.child(ui::button(label, move || {
                        c.update(|w| {
                            w.submit_action(
                                d.clone(),
                                WorkUserAction::ReconcileChild {
                                    child: decision.clone(),
                                    observation: observation.clone(),
                                },
                                format!("核对 {}：{label}", decision.execution_id),
                            )
                        })
                    }));
                }
                out = out
                    .child(ui::muted("核对目标后登记实际效果。本次子执行将结束。"))
                    .child(bar);
            }
        }
    }
    if let Some(env) = &d.environment {
        let status = match env.status {
            EnvironmentStatus::Preparing => "准备中",
            EnvironmentStatus::Ready => "就绪",
            EnvironmentStatus::Archived => "已归档",
            EnvironmentStatus::Cleaning => "清理中",
            EnvironmentStatus::Cleaned => "已清理",
        };
        out = out
            .child(ui::muted("工作副本"))
            .child(ui::label(format!("{} · {status}", env.directory.display())))
            .child(
                ui::toolbar()
                    .child(action(c, w, WorkActionKind::ArchiveEnvironment))
                    .child(action(c, w, WorkActionKind::CleanEnvironment)),
            );
    }
    out = out.child(ui::muted("资料授权"));
    for r in &d.view.spec.definition.mandate.resources {
        let text = match r {
            WorkResource::Directory { path, .. } => format!("目录：{}", path.display()),
            WorkResource::WebOrigin { origin } => format!("网站：{origin}"),
            WorkResource::CodingProject(p) => format!(
                "编码仓库：{} · {} · {}",
                p.repository.display(),
                p.base,
                if p.shell {
                    "可修改文件和执行宿主命令"
                } else {
                    "可修改文件"
                }
            ),
            WorkResource::WorkArtifacts => continue,
        };
        out = out.child(ui::label(text));
    }
    let u = &d.view.usage;
    out = out
        .child(ui::muted(if d.view.sources_available {
            "授权资料当前可读取"
        } else {
            "有来源不可用，请核对来源与授权"
        }))
        .child(ui::label(format!(
            "模型调用 {} 次 · {} Token · 活跃时间 {:.1} 秒",
            u.model_calls,
            u.total_tokens,
            u.active_ms as f64 / 1000.
        )));
    if u.unsettled_calls > 0 || u.open_segments > 0 {
        out = out.child(ui::muted(format!(
            "待结算调用 {} 次 · 活跃段 {} 个",
            u.unsettled_calls, u.open_segments
        )));
    }
    out = out
        .child(ui::muted(
            if d.view.spec.definition.completion == CompletionPolicy::HumanReview {
                "完成条件：人工审阅后验收"
            } else {
                "完成条件：正式交付后自动完成"
            },
        ))
        .child(
            d.view
                .recovery
                .iter()
                .map(|v| ui::muted(labels::recovery(*v))),
        );
    if let Some(a) = &w.attention {
        let status = match a.status {
            AttentionStatus::Pending => "待回答",
            AttentionStatus::Answered { .. } => "已回答",
            AttentionStatus::Superseded => "已失效",
        };
        out = out.child(ui::title(format!("问题 {} · {status}", a.id)));
        if d.attention.as_ref().is_some_and(|v| v.id == a.id) {
            if let Some(q) = &d.question {
                out = out
                    .child(ui::label(&q.text))
                    .child(d.choices.iter().map(|v| ui::muted(&v.text)));
            }
        }
        out = out.child(read(c, a.question.clone(), "问题原文", "读取问题原文"));
    }
    out.child(ui::muted(if w.drafts.contains_key(&d.view.work_id) {
        "补充资料与回答"
    } else {
        "已保留 32 项工作的编辑内容，请先清空一份草稿。"
    }))
    .into_element()
}

fn delivery(c: Controller, w: &WorkWorkspace) -> AnyElement {
    let Some(d) = &w.delivery else {
        return ui::muted("暂无正式交付。提出报告后还需完成本轮结算。").into_element();
    };
    let mut out = ui::column()
        .child(ui::title(format!(
            "交付 {} · 第 {} 轮 · 要求版本 {}",
            d.version, d.cycle_no, d.spec_revision
        )))
        .child(read(c, d.report.clone(), "交付报告", "报告"));
    for a in &d.artifacts {
        let requirement = w
            .seen
            .as_ref()
            .and_then(|detail| {
                detail
                    .view
                    .spec
                    .definition
                    .requirements
                    .iter()
                    .position(|r| r.key == a.requirement)
                    .and_then(|i| detail.requirements.get(i))
            })
            .map(|r| r.text.chars().take(60).collect::<String>())
            .unwrap_or_default();
        let label = format!("交付产物 · {requirement}");
        out = out.child(read(c, a.artifact.clone(), label.clone(), label));
    }
    out.child(body(c, w))
        .child(
            ui::toolbar()
                .child(action(c, w, WorkActionKind::Accept))
                .child(
                    ui::button("创建关联工作…", move || {
                        c.update(|w| w.related_form())
                    })
                    .disabled(!w.state.connected || w.state.identity_changed),
                ),
        )
        .into_element()
}

fn body(c: Controller, w: &WorkWorkspace) -> AnyElement {
    let Some(pin) = &w.body_pin else {
        return view().into_element();
    };
    let Some(b) =
        w.state.body.as_ref().filter(|b| {
            b.pin == *pin && w.seen.as_ref().is_some_and(|d| d.view.work_id == b.work_id)
        })
    else {
        return ui::muted("正在读取所选原文…").into_element();
    };
    let start = WorkCommand::Body {
        work: b.work_id,
        pin: pin.clone(),
        offset: 0,
        append: false,
    };
    let next = b.next.map(|offset| WorkCommand::Body {
        work: b.work_id,
        pin: pin.clone(),
        offset,
        append: true,
    });
    let mut out = ui::column()
        .child(ui::title(&w.body_title))
        .child(ui::muted(format!(
            "已载入 {}–{} / {} 字节",
            b.start,
            b.start + b.bytes.len() as u64,
            b.total
        )))
        .child(ui::markdown(b.display_text()))
        .child(
            ui::toolbar()
                .child(ui::button("另存为…", move || c.export()).disabled(w.state.exporting))
                .child(
                    ui::button("从开头读取", move || c.send(start.clone())).disabled(b.start == 0),
                )
                .child(command(c, "继续读取", next)),
        );
    if let Some(path) = w.state.exported_path(b.work_id, pin) {
        out = out.child(ui::muted(format!("已保存：{path}")));
    }
    out.into_element()
}

fn command(c: Controller, label: impl Into<String>, cmd: Option<WorkCommand>) -> AnyElement {
    let disabled = cmd.is_none();
    ui::button(label, move || {
        if let Some(cmd) = cmd.clone() {
            c.send(cmd)
        }
    })
    .disabled(disabled)
    .into_element()
}

fn operations(c: Controller, w: &WorkWorkspace) -> AnyElement {
    let work = w.seen.as_ref().map(|d| d.view.work_id);
    let mut out = ui::column();
    for op in w
        .state
        .operations
        .iter()
        .rev()
        .filter(|o| o.request.work().is_none() || o.request.work() == work || !o.terminal())
        .take(32)
    {
        let id = op.request.operation();
        let label = match &op.request {
            Submission::Create(_) => "创建工作",
            Submission::Command { body, .. } => match body.action {
                WorkUserAction::Accept { .. } => "验收交付",
                WorkUserAction::Pause => "暂停",
                WorkUserAction::Resume => "继续",
                WorkUserAction::Cancel => "取消",
                WorkUserAction::Answer { .. } => "回答",
                WorkUserAction::Reopen { .. } => "重新开启",
                WorkUserAction::Retry => "重试执行",
                _ => "更新工作",
            },
        };
        let result = match &op.outcome {
            Some(WorkOperationStatus::Accepted { .. }) => "已受理",
            Some(WorkOperationStatus::Rejected { .. }) => "未受理",
            _ if op.busy => "正在查回",
            _ => "结果待查回",
        };
        let mut bar = ui::toolbar().child(ui::label(format!("{label} · {result}")));
        if !op.terminal() {
            bar = bar
                .child(command(
                    c,
                    "查回结果",
                    (!op.busy && w.state.connected).then_some(WorkCommand::Lookup(id)),
                ))
                .child(command(
                    c,
                    "重试原请求",
                    (!op.busy && !op.quarantined && !w.state.identity_changed && w.state.connected)
                        .then_some(WorkCommand::Retry(id)),
                ));
        }
        if let Some(WorkOperationStatus::Accepted { receipt }) = &op.outcome {
            let id = receipt.work_id;
            bar = bar.child(ui::button("打开工作", move || {
                c.update(|w| w.select(id))
            }));
        }
        out = out.child(bar).child(op.error.as_ref().map(ui::error));
        if let Some(WorkOperationStatus::Rejected { message }) = &op.outcome {
            out = out.child(ui::error(message));
        }
        if op.quarantined {
            out = out.child(ui::muted(
                "工作历史已变化，原请求仅可查回；重新操作需核对当前版本。",
            ));
        }
    }
    out.into_element()
}

fn records(c: Controller, w: &WorkWorkspace, work: WorkId) -> AnyElement {
    let kind = w.history_kind;
    let kinds = [
        (RecordKind::Events, "事件"),
        (RecordKind::Inputs, "输入"),
        (RecordKind::Deliveries, "交付"),
        (RecordKind::Cycles, "轮次"),
        (RecordKind::Attention, "问题"),
        (RecordKind::Artifacts, "成果"),
    ];
    let mut out = ui::column().child(ui::work::tabs(kinds, kind, move |k| {
        c.update(|w| {
            w.history_kind = k;
            w.body_pin = None;
            w.send(WorkCommand::History {
                work,
                kind: k,
                after: None,
            });
        });
    }));
    if let Some((_, v)) = w.state.execution.as_ref().filter(|(id, _)| *id == work) {
        if let Some(view) = &v.harness {
            let workspace = view
                .decision
                .as_ref()
                .and_then(|d| d.workspace.as_deref())
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            out = out
                .child(ui::label(format!(
                    "执行器 · {} · {}",
                    view.executor().unwrap_or("尚未选定"),
                    view.status()
                )))
                .child(ui::muted(format!(
                    "{} · {}",
                    workspace,
                    view.decision
                        .as_ref()
                        .map(|d| d.reason.as_str())
                        .unwrap_or_default()
                )));
            if let Some(d) = &view.decision {
                for c in &d.candidates {
                    if let Some(reason) = &c.reason {
                        out = out.child(ui::muted(format!("{} · {reason}", c.profile_id)));
                    }
                }
            }
        }
        let v = &v.detail;
        let run = &v.run;
        out = out
            .child(ui::title(format!(
                "执行记录 · {} · {}",
                labels::run_status(run.status),
                labels::run_phase(run.phase)
            )))
            .child(ui::muted(format!(
                "开始于 {} · 尝试 {}",
                labels::time(run.started_at_ts),
                run.attempt
            )))
            .child(run.error.as_ref().map(ui::error));
        for step in &v.steps.items {
            out = out.child(ui::label(format!(
                "步骤 {} · {} · {} {}",
                step.step_id,
                labels::run_phase(step.phase),
                labels::step_status(step.status),
                step.error.as_deref().unwrap_or_default()
            )));
        }
        if let Some(pin) = &v.report {
            out = out.child(read(c, pin.clone(), "执行报告", "查看本次报告"));
        }
        out = out.child(
            ui::toolbar()
                .child(command(
                    c,
                    "刷新执行记录",
                    Some(WorkCommand::Execution {
                        work,
                        run: run.run_id.clone(),
                        after: 0,
                    }),
                ))
                .child(command(
                    c,
                    "下一页步骤",
                    v.steps.next.map(|after| WorkCommand::Execution {
                        work,
                        run: run.run_id.clone(),
                        after,
                    }),
                )),
        );
    }
    let mut next = None;
    if let Some((_, _, history)) = w
        .state
        .history
        .as_ref()
        .filter(|(id, k, _)| *id == work && *k == kind)
    {
        match history {
            HistoryPage::Facts(WorkQueryResult::Events(p)) => {
                next = p.next.map(|n| n.to_string());
                for e in &p.items {
                    out = out
                        .child(ui::label(labels::event(e.kind.clone())))
                        .child(ui::muted(format!(
                            "{} · 第 {} 轮 · 工作版本 {}",
                            labels::time(e.at_ms),
                            e.cycle_no,
                            e.revision
                        )));
                    if let Some(run) = &e.run_id {
                        out = out.child(command(
                            c,
                            "查看执行记录",
                            Some(WorkCommand::Execution {
                                work,
                                run: run.clone(),
                                after: 0,
                            }),
                        ));
                    }
                }
            }
            HistoryPage::Facts(WorkQueryResult::Inputs(p)) => {
                next = p.next.map(|n| n.to_string());
                for i in &p.items {
                    let status = match i.status {
                        InputStatus::Pending => "待处理",
                        InputStatus::Processed { .. } => "已处理",
                    };
                    out = out.child(read(
                        c,
                        i.source.clone(),
                        "输入原文",
                        format!("输入 {} · {status}", i.sequence),
                    ));
                }
            }
            HistoryPage::Facts(WorkQueryResult::Deliveries(p)) => {
                next = p.next.map(|n| n.to_string());
                for d in &p.items {
                    let version = d.version;
                    out = out.child(ui::button(
                        format!(
                            "交付 {version} · 第 {} 轮 · 要求版本 {}",
                            d.cycle_no, d.spec_revision
                        ),
                        move || {
                            c.update(|w| {
                                w.request_record(ReviewRecord::Delivery { work, version });
                            })
                        },
                    ));
                }
            }
            HistoryPage::Facts(WorkQueryResult::Cycles(p)) => {
                next = p.next.map(|n| n.to_string());
                for cycle in &p.items {
                    let status = match cycle.outcome {
                        Some(CycleOutcome::Completed { .. }) => "已完成",
                        Some(CycleOutcome::Cancelled { .. }) => "已取消",
                        None => "进行中",
                    };
                    out = out.child(ui::label(format!("第 {} 轮 · {status}", cycle.number)));
                }
            }
            HistoryPage::Facts(WorkQueryResult::Attention(p)) => {
                next = p.next.map(|n| n.to_string());
                for q in &p.items {
                    let id = q.id;
                    out = out.child(ui::button(
                        format!("问题 {id} · 第 {} 轮", q.cycle_no),
                        move || {
                            c.update(|w| {
                                w.request_record(ReviewRecord::Attention { work, id });
                            })
                        },
                    ));
                }
            }
            HistoryPage::Artifacts(p) => {
                next = p.next.clone();
                for (ix, v) in p.items.iter().enumerate() {
                    out = out.child(read(
                        c,
                        v.pin.clone(),
                        "成果内容",
                        format!(
                            "成果 {} · {} 字节 · {}",
                            ix + 1,
                            v.bytes,
                            labels::time(v.saved_at_ms)
                        ),
                    ));
                }
            }
            _ => {}
        }
    }
    out.child(
        ui::toolbar()
            .child(command(
                c,
                "第一页",
                Some(WorkCommand::History {
                    work,
                    kind,
                    after: None,
                }),
            ))
            .child(command(
                c,
                "下一页",
                next.map(|v| WorkCommand::History {
                    work,
                    kind,
                    after: Some(v),
                }),
            )),
    )
    .child(body(c, w))
    .into_element()
}
