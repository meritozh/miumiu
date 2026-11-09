//! Native work surfaces. Rendering uses retained review/editor state and issues
//! no reads or mutations; every action goes through WorkWorkspace.
use super::{
    client::WorkCommand,
    labels,
    list::Target,
    outbox::Submission,
    state::{HistoryPage, RecordKind},
    view::{Screen, Tab, WorkWorkspace},
};
use crate::work::*;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::Textarea,
    list::List,
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel},
    scroll::ScrollableElement as _,
    tab::{Tab as KitTab, TabBar},
    text::TextView,
    v_flex, ActiveTheme as _, Disableable as _, Selectable as _, StyledExt as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, AnyElement, Context, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled, Window,
};

impl WorkWorkspace {
    fn list_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.state.phase;
        let weak = cx.weak_entity();
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .justify_between()
                    .child(
                        Button::new("work-phase-filter")
                            .ghost()
                            .label(selected.map_or("全部工作", labels::phase))
                            .dropdown_menu(move |mut menu, _, _| {
                                for phase in labels::PHASES {
                                    let weak = weak.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(phase.map_or("全部工作", labels::phase))
                                            .checked(phase == selected)
                                            .on_click(move |_, _, cx| {
                                                let _ = weak.update(cx, |this, cx| {
                                                    this.send(WorkCommand::Filter(phase), cx);
                                                });
                                            }),
                                    );
                                }
                                menu
                            }),
                    )
                    .child(
                        Button::new("new-work")
                            .outline()
                            .label(if self.form.is_some() {
                                "继续编辑…"
                            } else {
                                "创建工作…"
                            })
                            .disabled(
                                !self.state.connected
                                    || !self.state.available
                                    || self.state.identity_changed,
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_form(None, window, cx)),
                            ),
                    ),
            )
            .child(List::new(&self.list).flex_1().min_h_0())
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        Button::new("refresh-work-list")
                            .ghost()
                            .label("刷新")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(WorkCommand::Refresh, cx);
                            })),
                    )
                    .child(
                        Button::new("next-work-list")
                            .ghost()
                            .label("加载更多")
                            .disabled(self.state.pages.back().is_none_or(|p| p.next.is_none()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(WorkCommand::NextList, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
    fn notices_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let read_binding = self
            .state
            .notifications
            .as_ref()
            .map(|n| WorkStoreBinding::from(&n.sync));
        let all_binding = read_binding.clone();
        let high_water = self.state.notifications.as_ref().map(|n| n.high_water);
        let next = self
            .state
            .notifications
            .as_ref()
            .and_then(|n| n.page.next.clone());
        let selected = {
            let list = self.notices.read(cx);
            list.delegate()
                .selected_row()
                .and_then(|i| list.delegate().rows.get(i))
                .and_then(|r| match &r.target {
                    Target::Notice(n, _) => Some(n.id),
                    _ => None,
                })
        };
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                h_flex()
                    .p_4()
                    .gap_3()
                    .flex_wrap()
                    .child(
                        div()
                            .text_lg()
                            .font_medium()
                            .child(format!("通知 · {} 条未读", self.unread())),
                    )
                    .child(
                        Checkbox::new("unread-notices")
                            .label("仅未读")
                            .checked(self.state.unread_only)
                            .on_click(cx.listener(|this, checked, _, cx| {
                                this.send(
                                    WorkCommand::Notifications {
                                        unread: *checked,
                                        after: None,
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("read-selected-notice")
                            .ghost()
                            .label("标记所选为已读")
                            .disabled(selected.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(id) = selected {
                                    this.send(
                                        WorkCommand::Read {
                                            request: ReadNotifications::Ids { ids: vec![id] },
                                            binding: read_binding
                                                .clone()
                                                .expect("visible notification"),
                                        },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("read-all-notices")
                            .ghost()
                            .label("全部标记已读")
                            .disabled(high_water.is_none() || self.unread() == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(high_water) = high_water {
                                    this.send(
                                        WorkCommand::Read {
                                            request: ReadNotifications::Through { high_water },
                                            binding: all_binding.clone().expect("visible inbox"),
                                        },
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .px_4()
                    .pb_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("打开通知后标记为已读。已读不会回答问题、验收交付或继续执行。"),
            )
            .child(List::new(&self.notices).flex_1().min_h_0())
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .child(
                        Button::new("first-notice-page")
                            .ghost()
                            .label("回到开头")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(
                                    WorkCommand::Notifications {
                                        unread: this.state.unread_only,
                                        after: None,
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("next-notice-page")
                            .ghost()
                            .label("下一页")
                            .disabled(next.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(
                                    WorkCommand::Notifications {
                                        unread: this.state.unread_only,
                                        after: next.clone(),
                                    },
                                    cx,
                                );
                            })),
                    ),
            )
            .into_any_element()
    }
    fn action_button(&self, kind: WorkActionKind, cx: &mut Context<Self>) -> Button {
        let hint = self
            .seen
            .as_ref()
            .and_then(|d| d.actions.iter().find(|a| a.action == kind));
        let allowed = hint.is_some_and(|a| a.available)
            && self.state.connected
            && !self.state.identity_changed;
        let button = Button::new(format!("work-action-{kind:?}"))
            .outline()
            .label(labels::action(kind))
            .disabled(!allowed)
            .on_click(cx.listener(move |this, _, window, cx| this.action(kind, window, cx)));
        match hint.and_then(|h| h.reason.clone()) {
            Some(reason) => button.tooltip(reason),
            None => button,
        }
    }
    fn text(&self, title: &'static str, value: &WorkText, cx: &mut Context<Self>) -> AnyElement {
        let pin = value.pin.clone();
        v_flex()
            .gap_1()
            .child(div().font_medium().child(title))
            .child(
                div().child(
                    value
                        .unavailable
                        .as_ref()
                        .map_or_else(|| value.text.clone(), |e| format!("原文不可用：{e}")),
                ),
            )
            .when(value.next_offset.is_some(), |el| {
                el.child(
                    Button::new(format!(
                        "full-{}",
                        serde_json::to_string(&pin).unwrap_or_default()
                    ))
                    .ghost()
                    .label("读取完整原文")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.read_body(pin.clone(), title.into(), cx)
                    })),
                )
            })
            .into_any_element()
    }
    fn overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(detail) = self.seen.clone() else {
            return div().into_any_element();
        };
        let usage = &detail.view.usage;
        let resources = &detail.view.spec.definition.mandate.resources;
        let attention = self.attention.as_ref();
        let question = attention.and_then(|attention| {
            detail
                .attention
                .as_ref()
                .filter(|a| a.id == attention.id)
                .and(detail.question.as_ref())
        });
        v_flex().gap_5()
            .child(self.text("目标", &detail.goal, cx))
            .child(v_flex().gap_3().child(div().font_medium().child("交付要求")).children(detail.requirements.iter().map(|r| self.text("要求", r, cx))))
            .when(!detail.constraints.is_empty(), |el| el.child(v_flex().gap_3().child(div().font_medium().child("约束")).children(detail.constraints.iter().map(|r| self.text("约束项", r, cx)))))
            .when(!detail.children.is_empty(), |el|el.child(v_flex().gap_2().child(div().font_medium().child("子执行")).children(detail.children.iter().enumerate().map(|(index,child)|{
                let mut row=v_flex().gap_1().child(format!("{} · {} · {:?}{}",match child.mode{WorkOrchestration::Graph=>"工作图",WorkOrchestration::Delegate=>"委派"},child.run_id,child.status,child.attempt.as_deref().map(|a|format!(" · {a}")).unwrap_or_default()));
                if child.status==crate::runtime::graph::GraphRunStatus::EffectUnknown && detail.view.active_run.is_none(){
                    if let Some(attempt)=&child.attempt{
                        let decision=ChildDecision {run_id:child.run_id.clone(),plan_revision:child.plan_revision,execution_id:attempt.clone(),reason:crate::runtime::graph::model::GraphSuspensionReason::EffectUnknown};
                        row=row.child("核对目标后登记实际效果。本次子执行将结束。").child(h_flex().gap_2().children([("已全部发生",ChildEffectObservation::Occurred),("仅部分发生",ChildEffectObservation::Partial),("未发生",ChildEffectObservation::Absent)].into_iter().enumerate().map(|(choice,(label,observation))|{
                            let detail=detail.clone();let decision=decision.clone();
                            Button::new(("reconcile-work-child",index*3+choice)).ghost().label(label).on_click(cx.listener(move|this,_,_,cx|{
                                this.submit_action(detail.clone(), WorkUserAction::ReconcileChild{child:decision.clone(),observation:observation.clone()},format!("核对 {}：{label}",decision.execution_id),cx)
                            }))
                        })));
                    }
                }
                row
            }))))
            .when_some(detail.environment.as_ref(), |el,env|el.child(v_flex().gap_1()
                .child(div().font_medium().child("工作副本"))
                .child(div().child(format!("{} · {}",env.directory.display(),match env.status {EnvironmentStatus::Preparing=>"准备中",EnvironmentStatus::Ready=>"就绪",EnvironmentStatus::Archived=>"已归档",EnvironmentStatus::Cleaning=>"清理中",EnvironmentStatus::Cleaned=>"已清理"})))
                .child(h_flex().gap_2().child(self.action_button(WorkActionKind::ArchiveEnvironment,cx)).child(self.action_button(WorkActionKind::CleanEnvironment,cx)))))
            .child(v_flex().gap_1().child(div().font_medium().child("资料授权")).children(resources.iter().filter_map(|resource| match resource { WorkResource::Directory { path, .. } => Some(format!("目录：{}", path.display())), WorkResource::WebOrigin { origin } => Some(format!("网站：{origin}")), WorkResource::CodingProject(p) => Some(format!("编码仓库：{} · {} · {}", p.repository.display(), p.base, if p.shell {"可修改文件和执行宿主命令"} else {"可修改文件"})), WorkResource::WorkArtifacts => None }).map(|text| div().child(text)))
                .child(div().text_color(cx.theme().muted_foreground).child(if detail.view.sources_available { "授权资料当前可读取" } else { "有来源不可用，请核对来源与授权" })))
            .child(v_flex().gap_1().child(div().font_medium().child("累计用量"))
                .child(div().child(format!("模型调用 {} 次 · {} Token · 活跃时间 {:.1} 秒", usage.model_calls, usage.total_tokens, usage.active_ms as f64 / 1000.)))
                .when(usage.unsettled_calls > 0 || usage.open_segments > 0, |el| el.child(div().child(format!("待结算调用 {} 次 · 活跃段 {} 个", usage.unsettled_calls, usage.open_segments))))
                .child(div().text_color(cx.theme().muted_foreground).child(format!("完成条件：{}", if detail.view.spec.definition.completion == CompletionPolicy::HumanReview { "人工审阅后验收" } else { "正式交付后自动完成" }))))
            .when(!detail.view.recovery.is_empty(), |el| el.child(v_flex().gap_1().child(div().font_medium().child("待恢复事项")).children(detail.view.recovery.iter().map(|reason| div().child(labels::recovery(*reason))))))
            .when_some(attention, |el, attention| {
                let pin = attention.question.clone();
                el.child(v_flex().gap_2().child(div().font_medium().child(format!("问题 {} · {}", attention.id, match attention.status { AttentionStatus::Pending => "待回答", AttentionStatus::Answered { .. } => "已回答", AttentionStatus::Superseded => "已失效" })))
                    .when_some(question, |el, question| el.child(div().child(question.text.clone())))
                    .when(question.is_some(), |el| el.children(detail.choices.iter().map(|choice| div().text_color(cx.theme().muted_foreground).child(choice.text.clone()))))
                    .child(Button::new("read-question").ghost().label("读取问题原文").on_click(cx.listener(move |this, _, _, cx| this.read_body(pin.clone(), "问题原文".into(), cx)))))
            })
            .when_some(self.drafts.get(&detail.view.work_id), |el, draft| el.child(v_flex().gap_2().child(div().font_medium().child("补充资料与回答")).child(Textarea::new(draft))
                .child(h_flex().gap_2().flex_wrap().child(self.action_button(WorkActionKind::Append, cx))
                    .when(attention.is_some(), |el| el.child(self.action_button(WorkActionKind::Answer, cx)).child(self.action_button(WorkActionKind::AnswerAndResume, cx))))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child("回答保留暂停状态；“回答并继续”明确解除暂停。已发送文字保留在编辑区。"))))
            .when(!self.drafts.contains_key(&detail.view.work_id), |el| el.child(div().text_color(cx.theme().muted_foreground).child("已保留 32 项工作的编辑内容。请先打开其中一项，清空不再需要的文字，再返回这里编辑。")))
            .child(self.body(cx))
            .into_any_element()
    }
    fn delivery_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(delivery) = &self.delivery else {
            return div()
                .text_color(cx.theme().muted_foreground)
                .child("暂无正式交付。提出报告后还需完成本轮结算。")
                .into_any_element();
        };
        let report = delivery.report.clone();
        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(div().font_medium().child(format!(
                        "交付 {} · 第 {} 轮 · 要求版本 {}",
                        delivery.version, delivery.cycle_no, delivery.spec_revision
                    )))
                    .child(
                        Button::new("open-delivery-report")
                            .ghost()
                            .label("报告")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.read_body(report.clone(), "交付报告".into(), cx)
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .children(delivery.artifacts.iter().map(|artifact| {
                        let pin = artifact.artifact.clone();
                        let label = self
                            .seen
                            .as_ref()
                            .and_then(|detail| {
                                detail
                                    .view
                                    .spec
                                    .definition
                                    .requirements
                                    .iter()
                                    .position(|r| r.key == artifact.requirement)
                                    .and_then(|i| detail.requirements.get(i))
                            })
                            .map(|text| text.text.chars().take(60).collect::<String>())
                            .unwrap_or_else(|| "交付产物".into());
                        Button::new(format!(
                            "delivery-{}-requirement-{}",
                            delivery.version, artifact.requirement
                        ))
                        .outline()
                        .label(format!("交付产物 · {}", label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.read_body(pin.clone(), format!("交付产物 · {label}"), cx)
                        }))
                    })),
            )
            .child(self.body(cx))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(self.action_button(WorkActionKind::Accept, cx))
                    .child(
                        Button::new("related-work")
                            .outline()
                            .label("创建关联工作…")
                            .disabled(!self.state.connected || self.state.identity_changed)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.related_form(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("验收只针对这里显示的交付版本。后续更新不会替换正在阅读的报告。"),
            )
            .into_any_element()
    }
    fn body(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(pin) = &self.body_pin else {
            return div().into_any_element();
        };
        let Some(body) = self.state.body.as_ref().filter(|b| {
            &b.pin == pin
                && self
                    .seen
                    .as_ref()
                    .is_some_and(|d| d.view.work_id == b.work_id)
        }) else {
            return div()
                .text_color(cx.theme().muted_foreground)
                .child("正在读取所选原文…")
                .into_any_element();
        };
        let next = body.next;
        let work = body.work_id;
        let pin = pin.clone();
        let first = pin.clone();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(div().font_medium().child(self.body_title.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "已载入 {}–{} / {} 字节",
                                body.start,
                                body.start + body.bytes.len() as u64,
                                body.total
                            )),
                    )
                    .child(
                        Button::new("export-exact-content")
                            .ghost()
                            .label(if self.state.exporting {
                                "正在保存"
                            } else {
                                "另存为…"
                            })
                            .disabled(self.state.exporting)
                            .on_click(cx.listener(|this, _, window, cx| this.export(window, cx))),
                    ),
            )
            .child(
                TextView::markdown(
                    format!(
                        "work-body-{}",
                        serde_json::to_string(&body.pin).unwrap_or_default()
                    ),
                    body.display_text(),
                )
                .selectable(true),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("body-start")
                            .ghost()
                            .label("从开头读取")
                            .disabled(body.start == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(
                                    WorkCommand::Body {
                                        work,
                                        pin: first.clone(),
                                        offset: 0,
                                        append: false,
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("body-more")
                            .ghost()
                            .label("继续读取")
                            .disabled(next.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(offset) = next {
                                    this.send(
                                        WorkCommand::Body {
                                            work,
                                            pin: pin.clone(),
                                            offset,
                                            append: true,
                                        },
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .when_some(self.state.exported_path(work, &body.pin), |el, path| {
                el.child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("已保存：{path}")),
                )
            })
            .into_any_element()
    }
    fn execution_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some((work, execution)) = self
            .state
            .execution
            .as_ref()
            .filter(|(work, _)| self.seen.as_ref().is_some_and(|d| d.view.work_id == *work))
        else {
            return div().into_any_element();
        };
        let work = *work;
        let run = execution.run.run_id.clone();
        let refresh_run = run.clone();
        let next = execution.steps.next;
        v_flex()
            .gap_2()
            .py_3()
            .child(div().font_semibold().child(format!(
                "执行记录 · {} · {}",
                labels::run_status(execution.run.status),
                labels::run_phase(execution.run.phase)
            )))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "开始于 {} · 尝试 {}",
                        labels::time(execution.run.started_at_ts),
                        execution.run.attempt
                    )),
            )
            .when_some(execution.run.error.clone(), |el, error| {
                el.child(div().text_color(cx.theme().danger).child(error))
            })
            .children(execution.steps.items.iter().map(|step| {
                div().text_sm().child(format!(
                    "步骤 {} · {} · {}{}",
                    step.step_id,
                    labels::run_phase(step.phase),
                    labels::step_status(step.status),
                    step.error
                        .as_ref()
                        .map_or(String::new(), |e| format!(" · {e}"))
                ))
            }))
            .when_some(execution.report.clone(), |el, pin| {
                el.child(
                    Button::new("execution-report")
                        .ghost()
                        .label("查看本次报告")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.read_body(pin.clone(), "执行报告".into(), cx)
                        })),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("execution-refresh")
                            .ghost()
                            .label("刷新执行记录")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(
                                    WorkCommand::Execution {
                                        work,
                                        run: refresh_run.clone(),
                                        after: 0,
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("execution-next")
                            .ghost()
                            .label("下一页步骤")
                            .disabled(next.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(after) = next {
                                    this.send(
                                        WorkCommand::Execution {
                                            work,
                                            run: run.clone(),
                                            after,
                                        },
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .into_any_element()
    }
    fn records_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(work) = self.seen.as_ref().map(|d| d.view.work_id) else {
            return div().into_any_element();
        };
        let kinds = [
            (RecordKind::Events, "事件"),
            (RecordKind::Inputs, "输入"),
            (RecordKind::Deliveries, "交付"),
            (RecordKind::Cycles, "轮次"),
            (RecordKind::Attention, "问题"),
            (RecordKind::Artifacts, "成果"),
        ];
        let mut rows = Vec::<AnyElement>::new();
        let mut next = None;
        if let Some((id, kind, result)) = &self.state.history {
            if *id == work && *kind == self.history_kind {
                match result {
                    HistoryPage::Facts(WorkQueryResult::Events(page)) => {
                        next = page.next.map(|v| v.to_string());
                        for event in &page.items {
                            rows.push(
                                v_flex()
                                    .gap_1()
                                    .py_2()
                                    .child(div().child(labels::event(event.kind.clone())))
                                    .when_some(event.run_id.clone(), |el, run| {
                                        el.child(
                                            Button::new(format!(
                                                "execution-event-{}",
                                                event.sequence
                                            ))
                                            .ghost()
                                            .label("查看执行记录")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.send(
                                                    WorkCommand::Execution {
                                                        work,
                                                        run: run.clone(),
                                                        after: 0,
                                                    },
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "{} · 第 {} 轮 · 工作版本 {}",
                                                labels::time(event.at_ms),
                                                event.cycle_no,
                                                event.revision
                                            )),
                                    )
                                    .into_any_element(),
                            );
                        }
                    }
                    HistoryPage::Facts(WorkQueryResult::Inputs(page)) => {
                        next = page.next.map(|v| v.to_string());
                        for input in &page.items {
                            let pin = input.source.clone();
                            rows.push(
                                Button::new(format!("work-input-{}", input.sequence))
                                    .ghost()
                                    .label(format!(
                                        "输入 {} · {}",
                                        input.sequence,
                                        match input.status {
                                            InputStatus::Pending => "待处理",
                                            InputStatus::Processed { .. } => "已处理",
                                        }
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.read_body(pin.clone(), "输入原文".into(), cx)
                                    }))
                                    .into_any_element(),
                            );
                        }
                    }
                    HistoryPage::Facts(WorkQueryResult::Deliveries(page)) => {
                        next = page.next.map(|v| v.to_string());
                        for delivery in &page.items {
                            let version = delivery.version;
                            rows.push(
                                Button::new(format!("history-delivery-{version}"))
                                    .ghost()
                                    .label(format!(
                                        "交付 {version} · 第 {} 轮 · 要求版本 {}",
                                        delivery.cycle_no, delivery.spec_revision
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.delivery = None;
                                        this.send(WorkCommand::Delivery { work, version }, cx);
                                    }))
                                    .into_any_element(),
                            );
                        }
                    }
                    HistoryPage::Facts(WorkQueryResult::Cycles(page)) => {
                        next = page.next.map(|v| v.to_string());
                        for cycle in &page.items {
                            rows.push(
                                div()
                                    .py_2()
                                    .child(format!(
                                        "第 {} 轮 · {}",
                                        cycle.number,
                                        match cycle.outcome {
                                            Some(CycleOutcome::Completed { .. }) => "已完成",
                                            Some(CycleOutcome::Cancelled { .. }) => "已取消",
                                            None => "进行中",
                                        }
                                    ))
                                    .into_any_element(),
                            );
                        }
                    }
                    HistoryPage::Facts(WorkQueryResult::Attention(page)) => {
                        next = page.next.map(|v| v.to_string());
                        for question in &page.items {
                            let id = question.id;
                            rows.push(
                                Button::new(format!("history-question-{id}"))
                                    .ghost()
                                    .label(format!("问题 {id} · 第 {} 轮", question.cycle_no))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.attention = None;
                                        this.send(WorkCommand::Attention { work, id }, cx);
                                    }))
                                    .into_any_element(),
                            );
                        }
                    }
                    HistoryPage::Artifacts(page) => {
                        next = page.next.clone();
                        for (ix, artifact) in page.items.iter().enumerate() {
                            let pin = artifact.pin.clone();
                            rows.push(
                                Button::new(format!(
                                    "record-artifact-{}-{}",
                                    artifact.pin.record.id, artifact.pin.revision
                                ))
                                .ghost()
                                .label(format!(
                                    "成果 {} · {} 字节 · {}",
                                    ix + 1,
                                    artifact.bytes,
                                    labels::time(artifact.saved_at_ms)
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.read_body(pin.clone(), "成果内容".into(), cx)
                                }))
                                .into_any_element(),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        let kind = self.history_kind;
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .children(kinds.into_iter().map(|(kind, label)| {
                        Button::new(format!("record-kind-{kind:?}"))
                            .ghost()
                            .label(label)
                            .selected(kind == self.history_kind)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.history_kind = kind;
                                this.body_pin = None;
                                this.send(
                                    WorkCommand::History {
                                        work,
                                        kind,
                                        after: None,
                                    },
                                    cx,
                                );
                            }))
                    })),
            )
            .child(self.execution_panel(cx))
            .children(rows)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("record-first-page")
                            .ghost()
                            .label("第一页")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(
                                    WorkCommand::History {
                                        work,
                                        kind,
                                        after: None,
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("record-next-page")
                            .ghost()
                            .label("下一页")
                            .disabled(next.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(after) = next.clone() {
                                    this.send(
                                        WorkCommand::History {
                                            work,
                                            kind,
                                            after: Some(after),
                                        },
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .child(self.body(cx))
            .into_any_element()
    }
    fn operations(&self, cx: &mut Context<Self>) -> AnyElement {
        let work = self.seen.as_ref().map(|d| d.view.work_id);
        v_flex()
            .gap_2()
            .children(
                self.state
                    .operations
                    .iter()
                    .rev()
                    .filter(|o| {
                        o.request.work().is_none() || o.request.work() == work || !o.terminal()
                    })
                    .take(32)
                    .map(|operation| {
                        let id = operation.request.operation();
                        let label = match &operation.request {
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
                        let result = match &operation.outcome {
                            Some(WorkOperationStatus::Accepted { .. }) => "已受理",
                            Some(WorkOperationStatus::Rejected { .. }) => "未受理",
                            _ if operation.busy => "正在查回",
                            _ => "结果待查回",
                        };
                        let receipt_work = match &operation.outcome {
                            Some(WorkOperationStatus::Accepted { receipt }) => {
                                Some(receipt.work_id)
                            }
                            _ => None,
                        };
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(div().child(format!("{label} · {result}")))
                                    .when(!operation.terminal(), |el| {
                                        el.child(
                                            Button::new(format!("lookup-{id}"))
                                                .ghost()
                                                .label("查回结果")
                                                .disabled(operation.busy || !self.state.connected)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.send(WorkCommand::Lookup(id), cx);
                                                })),
                                        )
                                        .child(
                                            Button::new(format!("retry-{id}"))
                                                .ghost()
                                                .label("重试原请求")
                                                .disabled(
                                                    operation.busy
                                                        || operation.quarantined
                                                        || self.state.identity_changed
                                                        || !self.state.connected,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.send(WorkCommand::Retry(id), cx);
                                                })),
                                        )
                                    })
                                    .when_some(receipt_work, |el, work| {
                                        el.child(
                                            Button::new(format!("open-receipt-{id}"))
                                                .ghost()
                                                .label("打开工作")
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.select(work, window, cx)
                                                    },
                                                )),
                                        )
                                    }),
                            )
                            .when_some(operation.error.clone(), |el, error| {
                                el.child(div().text_color(cx.theme().danger).child(error))
                            })
                            .when_some(
                                match &operation.outcome {
                                    Some(WorkOperationStatus::Rejected { message }) => {
                                        Some(message.clone())
                                    }
                                    _ => None,
                                },
                                |el, message| {
                                    el.child(div().text_color(cx.theme().danger).child(message))
                                },
                            )
                            .when(operation.quarantined, |el| {
                                el.child(div().text_color(cx.theme().warning).child(
                                    "工作历史已变化，原请求仅可查回；重新操作需核对当前版本。",
                                ))
                            })
                    }),
            )
            .into_any_element()
    }
    fn detail_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.form_visible {
            if let Some(form) = &self.form {
                return v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(form.clone()))
                    .child(
                        Button::new("discard-work-form")
                            .ghost()
                            .label("放弃保留的草稿")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form_visible = false;
                                this.form = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element();
            }
        }
        let Some(detail) = self.seen.clone() else {
            return v_flex()
                .p_6()
                .gap_3()
                .child(div().text_color(cx.theme().muted_foreground).child(
                    if self.state.selected.is_some() {
                        "正在读取工作详情…"
                    } else {
                        "从列表选择工作，或创建一项新工作。"
                    },
                ))
                .child(self.operations(cx))
                .into_any_element();
        };
        let latest = self
            .state
            .detail(detail.view.work_id)
            .filter(|d| d.view.revision > detail.view.revision);
        let current_phase = latest.map_or(detail.view.phase, |d| d.view.phase);
        let tab_ix = match self.tab {
            Tab::Overview => 0,
            Tab::Delivery => 1,
            Tab::Records => 2,
        };
        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_lg()
                                    .font_medium()
                                    .truncate()
                                    .child(detail.goal.text.clone()),
                            )
                            .child(
                                Button::new("work-back-to-list")
                                    .ghost()
                                    .label("返回列表")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.narrow_detail = false;
                                        this.list.update(cx, |s, cx| s.focus(window, cx));
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{}{} · 第 {} 轮 · 要求版本 {}",
                                labels::phase(current_phase),
                                if detail.view.stop_requested {
                                    " · 正在停止"
                                } else {
                                    ""
                                },
                                detail.view.cycle_no,
                                detail.view.spec.revision
                            )),
                    )
                    .when_some(latest, |el, latest| {
                        el.child(
                            h_flex()
                                .gap_2()
                                .flex_wrap()
                                .child(div().text_sm().text_color(cx.theme().warning).child(
                                    format!(
                                        "工作已有更新（版本 {}）。当前仍显示版本 {}。",
                                        latest.view.revision, detail.view.revision
                                    ),
                                ))
                                .child(
                                    Button::new("load-current-work-version")
                                        .outline()
                                        .label("查看最新版本")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.current_version(window, cx)
                                        })),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(self.action_button(WorkActionKind::Amend, cx))
                            .when(detail.view.pause.is_some(), |el| {
                                el.child(self.action_button(WorkActionKind::Resume, cx))
                            })
                            .when(
                                detail.view.pause.is_none() && detail.view.outcome.is_none(),
                                |el| el.child(self.action_button(WorkActionKind::Pause, cx)),
                            )
                            .when(!detail.view.recovery.is_empty(), |el| {
                                el.child(self.action_button(WorkActionKind::Retry, cx))
                            })
                            .when(detail.view.outcome.is_none(), |el| {
                                el.child(self.action_button(WorkActionKind::Cancel, cx))
                            })
                            .when(detail.view.outcome.is_some(), |el| {
                                el.child(self.action_button(WorkActionKind::Reopen, cx))
                            }),
                    ),
            )
            .child(
                TabBar::new("work-detail-tabs")
                    .selected_index(tab_ix)
                    .children([
                        KitTab::new().label("概览"),
                        KitTab::new().label("交付"),
                        KitTab::new().label("记录"),
                    ])
                    .on_click(cx.listener(|this, index, _, cx| {
                        this.open_tab([Tab::Overview, Tab::Delivery, Tab::Records][*index], cx)
                    })),
            )
            .child(
                div()
                    .id(format!(
                        "work-detail-scroll-{}-{tab_ix}",
                        detail.view.work_id
                    ))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .p_4()
                            .gap_5()
                            .child(match self.tab {
                                Tab::Overview => self.overview(cx),
                                Tab::Delivery => self.delivery_panel(cx),
                                Tab::Records => self.records_panel(cx),
                            })
                            .child(self.operations(cx))
                            .child(
                                Button::new("work-technical-details")
                                    .ghost()
                                    .label(if self.technical {
                                        "收起技术详情"
                                    } else {
                                        "技术详情"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.technical = !this.technical;
                                        cx.notify();
                                    })),
                            )
                            .when(self.technical, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(
                                            serde_json::to_string_pretty(&detail.view)
                                                .unwrap_or_default(),
                                        ),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }
}
impl Render for WorkWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(reason) = &self.state.unavailable_reason {
            return v_flex()
                .size_full()
                .min_w_0()
                .min_h_0()
                .p_4()
                .gap_3()
                .child(div().text_base().child("工作尚未启用"))
                .child(
                    TextView::markdown("work-enablement-guide", reason.clone()).selectable(true),
                );
        }
        let rem = window.rem_size();
        // ResizablePanel consumes physical sizes; derive them from the active
        // rem scale at this measured window boundary.
        let narrow = window.viewport_size().width < rem * 62.;
        let content = if self.screen == Screen::Notifications {
            self.notices_panel(cx)
        } else if narrow {
            if self.narrow_detail || self.form_visible {
                self.detail_panel(cx)
            } else {
                self.list_panel(cx)
            }
        } else {
            h_resizable("work-master-detail")
                .child(
                    resizable_panel()
                        .size(rem * 22.)
                        .size_range(rem * 16. ..rem * 36.)
                        .child(self.list_panel(cx)),
                )
                .child(resizable_panel().child(self.detail_panel(cx)))
                .into_any_element()
        };
        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .text_sm()
            .when(!self.state.available && self.state.error.is_none(), |el| {
                el.child(div().p_4().child(if self.state.revision == 0 {
                    "正在连接工作服务…"
                } else {
                    "当前服务尚未启用工作能力。"
                }))
            })
            .when_some(
                self.error.clone().or_else(|| self.state.error.clone()),
                |el, message| {
                    el.child(
                        div()
                            .px_4()
                            .py_2()
                            .text_color(cx.theme().danger)
                            .child(message),
                    )
                },
            )
            .when(!self.state.connected && self.state.available, |el| {
                el.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_color(cx.theme().warning)
                        .child("工作连接已断开，正在恢复。草稿和待查回操作已保留。"),
                )
            })
            .when(self.state.identity_changed, |el| {
                el.child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .gap_2()
                        .child(div().child("工作历史发生变化，请核对当前列表。"))
                        .child(
                            Button::new("acknowledge-work-store")
                                .outline()
                                .label("已核对当前存储")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.send(WorkCommand::AcknowledgeStore, cx);
                                })),
                        ),
                )
            })
            .child(div().flex_1().min_h_0().child(content))
    }
}
