//! Window-owned next-turn grants and controls bound to the displayed attempt.
use super::snapshot::ChatSnapshot;
use crate::{
    daemon::{
        client::{ChatSubmission, DaemonClient},
        harness::{BoundCommand, HarnessRunView},
    },
    harness::{
        ledger::{ApprovalPhase, ArtifactRef, AttemptPhase, ControlAction, ControlReceipt},
        HarnessSelection, RoutingDecision,
    },
};
use miumiu_ui as ui;
use nsh_core::prelude::*;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) enum Operation {
    Probe(HarnessSelection),
    Input(ChatSubmission),
    Goals,
    Prefer(Option<String>),
    Control(BoundCommand),
    Read(ArtifactRef),
}
impl Operation {
    pub async fn perform(self, client: &DaemonClient, session: &str) -> anyhow::Result<String> {
        match self {
            Self::Input(request) => {
                let receipt = client.admit_chat(session, &request).await?;
                let input = receipt.get("input").unwrap_or(&receipt);
                Ok(format!(
                    "输入 {} · {}",
                    request.message_id,
                    serde_json::to_string(input)?
                ))
            }
            Self::Goals => {
                let rows: crate::work::Page<crate::work::SessionGoal> = client
                    .get_json(
                        &format!(
                            "/v1/sessions/{}/goals",
                            DaemonClient::path_segment(session)?
                        ),
                        &[],
                    )
                    .await?;
                if rows.items.is_empty() {
                    return Ok("此会话没有个人目标".into());
                }
                let mut text = vec![];
                for g in rows.items {
                    text.push(format!(
                        "{} · {} · 第 {}/{} 轮",
                        g.work_id, g.goal.text, g.state.rounds_used, g.state.max_rounds
                    ));
                    text.push(format!("计划 · {:?} · {}", g.state.review, g.plan.text));
                    for todo in g.todo {
                        text.push(format!(
                            "{} · {}",
                            if todo.delivered {
                                "已交付"
                            } else {
                                "待交付"
                            },
                            todo.text.text
                        ));
                    }
                }
                if rows.next.is_some() {
                    text.push("更多目标可在工作列表中查看".into());
                }
                Ok(text.join("\n"))
            }
            Self::Prefer(profile) => {
                client.prefer_harness(session, profile.as_deref()).await?;
                Ok("会话偏好已保存".into())
            }
            Self::Probe(selection) => {
                let decision: RoutingDecision = client
                    .post_json("/v1/harness/candidates", &selection)
                    .await?;
                Ok(candidate_rows(&decision).join("\n"))
            }
            Self::Control(command) => {
                let receipt: ControlReceipt = client
                    .post_json("/v1/harness/attempts/control", &command)
                    .await?;
                Ok(format!(
                    "命令 {} · {:?} · {:?}",
                    receipt.command_id, receipt.status, receipt.phase
                ))
            }
            Self::Read(pin) => {
                #[derive(serde::Deserialize)]
                struct Artifact {
                    text: String,
                }
                let body: Artifact = client.post_json("/v1/harness/artifacts/read", &pin).await?;
                Ok(body.text)
            }
        }
    }
}
fn candidate_rows(decision: &RoutingDecision) -> Vec<String> {
    decision
        .candidates
        .iter()
        .map(|c| {
            format!(
                "{} · {} · {}",
                c.profile_id,
                c.version,
                c.detail
                    .as_deref()
                    .or(c.reason.as_deref())
                    .unwrap_or("可选")
            )
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct SelectionEditor {
    profile: Signal<String>,
    checkout: Signal<String>,
    history: Signal<bool>,
    preferences: Signal<bool>,
    approve: Signal<bool>,
    note: Signal<String>,
    queue_text: Signal<String>,
    queued: Signal<Option<ChatSubmission>>,
    pub open: Signal<bool>,
}
impl SelectionEditor {
    pub fn new() -> Self {
        Self {
            profile: signal(String::new()),
            checkout: signal(String::new()),
            history: signal(false),
            preferences: signal(false),
            approve: signal(false),
            note: signal(String::new()),
            queue_text: signal(String::new()),
            queued: signal(None),
            open: signal(false),
        }
    }
    pub fn clear(self) {
        self.profile.set(String::new());
        self.checkout.set(String::new());
        self.history.set(false);
        self.preferences.set(false);
        self.approve.set(false);
        self.note.set(String::new());
        self.queue_text.set(String::new());
        self.queued.set(None);
        self.open.set(false);
    }
    pub fn selection(self) -> HarnessSelection {
        let profile = self.profile.get_untracked();
        let checkout = self.checkout.get_untracked();
        HarnessSelection {
            fixed: (!profile.trim().is_empty()).then(|| profile.trim().into()),
            read_only: !checkout.trim().is_empty(),
            workspace: (!checkout.trim().is_empty()).then(|| checkout.trim().into()),
            disclose_history: self.history.get_untracked(),
            disclose_preferences: self.preferences.get_untracked(),
            approve_writes: self.approve.get_untracked(),
            ..Default::default()
        }
    }
    pub fn panel(
        self,
        snapshot: Signal<Arc<ChatSnapshot>>,
        send: impl Fn(Operation) + Copy + 'static,
    ) -> AnyElement {
        let profile = ui::input("留空自动选择")
            .value(self.profile)
            .on_change(move |v: &str| self.profile.set(v.into()));
        let checkout = ui::input("已授权的完整目录")
            .value(self.checkout)
            .on_change(move |v: &str| self.checkout.set(v.into()));
        let note = ui::input("交接原因或核实证据引用")
            .value(self.note)
            .on_change(move |v: &str| self.note.set(v.into()));
        let queue_input = ui::input("输入后续消息或下一步补充")
            .value(self.queue_text)
            .on_change(move |v: &str| self.queue_text.set(v.into()));
        let mut queue_controls = ui::row();
        use crate::harness::inbox::InputKind;
        for (title, kind) in [
            ("排队跟进", InputKind::Followup),
            ("指导下一步", InputKind::Steer),
            ("注入上下文", InputKind::Inject),
        ] {
            queue_controls = queue_controls.child(
                ui::button(title, move || {
                    let text = self.queue_text.get_untracked();
                    if text.trim().is_empty() {
                        return;
                    }
                    let mut request = ChatSubmission::new(text.clone(), text);
                    request.input_kind = kind;
                    if kind == InputKind::Followup {
                        request.harness = self.selection();
                    }
                    self.queued.set(Some(request.clone()));
                    self.queue_text.set(String::new());
                    send(Operation::Input(request));
                })
                .disabled(move || self.queue_text.get().trim().is_empty()),
            );
        }
        ui::scroller()
            .max_h(px(320.))
            .child(
                ui::column()
                    .child(ui::form::field("本轮执行器", profile))
                    .child(ui::form::field("只读 checkout", checkout))
                    .child(ui::form::checkbox(
                        "向本轮执行器披露可见会话历史",
                        self.history,
                        |_| {},
                    ))
                    .child(ui::form::checkbox(
                        "向本轮执行器披露个人偏好",
                        self.preferences,
                        |_| {},
                    ))
                    .child(ui::form::checkbox("每次写入前审批", self.approve, |_| {}))
                    .child(
                        ui::row()
                            .child(ui::button("查看候选", move || {
                                let mut selection = self.selection();
                                selection.fixed = None;
                                send(Operation::Probe(selection));
                            }))
                            .child(ui::button("保存为会话偏好", move || {
                                send(Operation::Prefer(self.selection().fixed))
                            })),
                    )
                    .child(dynamic(move || {
                        snapshot
                            .with(|s| s.harness.preference.clone())
                            .map(|p| ui::muted(format!("会话偏好 · {p}")))
                    }))
                    .child(ui::button("查看会话目标与待办", move || {
                        send(Operation::Goals)
                    }))
                    .child(ui::form::field("会话输入", queue_input))
                    .child(queue_controls)
                    .child(
                        ui::button("重提上次输入", move || {
                            if let Some(r) = self.queued.get_untracked() {
                                send(Operation::Input(r));
                            }
                        })
                        .disabled(move || self.queued.get().is_none()),
                    )
                    .child(dynamic(move || {
                        snapshot.with(|s| {
                            s.harness.queued_request.as_ref().map(|r| {
                                ui::muted(format!(
                                    "输入 {} · 队列位置 {}",
                                    r.message_id, r.sequence
                                ))
                            })
                        })
                    }))
                    .child(ui::form::field("操作依据", note))
                    .child(dynamic(move || {
                        snapshot
                            .with(|s| s.harness.latest.as_ref().map(|run| self.current(run, send)))
                    }))
                    .child(dynamic(move || {
                        snapshot
                            .with(|s| s.harness_feedback.clone())
                            .map(|text| ui::label(text.to_string()))
                    })),
            )
            .into_element()
    }
    fn current(self, run: &HarnessRunView, send: impl Fn(Operation) + Copy + 'static) -> View {
        let mut panel = ui::column().child(ui::label(format!(
            "{} · {} · 游标 {}",
            run.run_id,
            run.status(),
            run.cursor
        )));
        if let Some(d) = &run.decision {
            panel = panel
                .child(ui::muted(format!(
                    "{} · {}",
                    d.selected.as_deref().unwrap_or("尚未选中"),
                    d.reason
                )))
                .child(
                    candidate_rows(d)
                        .into_iter()
                        .map(ui::muted)
                        .collect::<Vec<_>>(),
                );
        }
        let usage = run.usage.as_ref().map_or_else(
            || "用量未报告".into(),
            |u| format!("输入 {} · 输出 {} tokens", u.input_tokens, u.output_tokens),
        );
        panel = panel.child(ui::muted(usage));
        if let Some(grant) = &run.grants {
            let access = if grant.read_only {
                "只读"
            } else if grant.approve_writes {
                "写入前审批"
            } else {
                "按已授予的工具权限执行"
            };
            panel = panel.child(ui::muted(access));
            if let Some(root) = &grant.workspace {
                panel = panel.child(ui::muted(format!("工作区 · {}", root.display())));
            }
            if let Some(rev) = &grant.checkout_revision {
                panel = panel.child(ui::muted(format!("checkout · {rev}")));
            }
            if grant.disclose_history {
                panel = panel.child(ui::muted("已披露获准的会话历史"));
            }
            if grant.disclose_preferences {
                panel = panel.child(ui::muted("已授权披露个人偏好"));
            }
        }
        if run.completed_effects > 0 {
            panel = panel.child(ui::label(format!(
                "已记录动作回执 {} 条",
                run.completed_effects
            )));
            for effect in &run.recent_effects {
                panel = panel.child(ui::muted(format!(
                    "{} · {}",
                    effect.action_id, effect.outcome
                )));
            }
        }
        if let Some(applied) = run.work_report_applicable {
            panel = panel.child(ui::muted(if applied {
                "工作版本允许应用本轮报告"
            } else {
                "工作版本已变化，本轮报告已隔离"
            }));
        }
        let Some(key) = run.key.clone() else {
            return panel;
        };
        let rev = run.control_revision;
        panel = panel.child(ui::muted(format!(
            "尝试 {} · 代次 {}",
            key.attempt_id, key.fence
        )));
        let submit = move |action: ControlAction| {
            send(Operation::Control(BoundCommand::observed(
                key.clone(),
                rev,
                action,
            )))
        };
        let submit = stored(submit);
        for a in run
            .approvals
            .iter()
            .filter(|a| a.phase == ApprovalPhase::Pending)
        {
            let allow = a.clone();
            let deny = allow.clone();
            panel = panel
                .child(ui::label(format!(
                    "{} · 有效至 {}",
                    a.description, a.expires_at_ms
                )))
                .child(
                    ui::row()
                        .child(ui::button("允许本次动作", move || {
                            submit.with(|issue| {
                                issue(ControlAction::Approve {
                                    approval_id: allow.approval_id.clone(),
                                    action_digest: allow.action_digest.clone(),
                                })
                            })
                        }))
                        .child(ui::button("拒绝本次动作", move || {
                            submit.with(|issue| {
                                issue(ControlAction::Deny {
                                    approval_id: deny.approval_id.clone(),
                                    action_digest: deny.action_digest.clone(),
                                })
                            })
                        })),
                );
        }
        if matches!(run.phase.as_str(), "dispatching" | "running" | "stopping") {
            panel = panel.child(
                ui::row()
                    .child(ui::button("请求停止", move || {
                        submit.with(|issue| issue(ControlAction::Cancel))
                    }))
                    .child(
                        ui::button("交给指定执行器", move || {
                            if let Some(profile_id) = self.selection().fixed {
                                submit.with(|issue| {
                                    issue(ControlAction::Handoff {
                                        profile_id,
                                        reason: self.note.get_untracked(),
                                    })
                                });
                            }
                        })
                        .disabled(move || {
                            self.profile.get().trim().is_empty()
                                || self.note.get().trim().is_empty()
                        }),
                    ),
            );
        }
        if run.phase == "needs_reconciliation" {
            panel = panel.child(
                run.pending_actions
                    .iter()
                    .map(|p| ui::muted(format!("待核实动作 · {p}")))
                    .collect::<Vec<_>>(),
            );
            for (label, outcome) in [
                ("确认已完成", AttemptPhase::Settled),
                ("确认已失败", AttemptPhase::Failed),
                ("确认已取消", AttemptPhase::Cancelled),
            ] {
                panel = panel.child(
                    ui::button(label, move || {
                        submit.with(|issue| {
                            issue(ControlAction::Reconcile {
                                evidence: self.note.get_untracked(),
                                actor: "local-user".into(),
                                outcome,
                            })
                        })
                    })
                    .disabled(move || self.note.get().trim().is_empty()),
                );
            }
        }
        for pin in &run.artifacts {
            let pin = pin.clone();
            panel = panel.child(ui::button(
                format!("{} · v{} · {} B", pin.id, pin.revision, pin.bytes),
                move || send(Operation::Read(pin.clone())),
            ));
        }
        panel
    }
}
