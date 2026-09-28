// gpui-kit facade aliases (mechanical shim — call sites keep gpui:: / gpui_component:: paths).
use gpui_kit as gpui;
use gpui_kit::component as gpui_component;

use gpui::base::StyledExt as _;
use gpui::{
    div, prelude::FluentBuilder as _, px, AnyElement, App, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled,
};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, IconName,
};

use crate::agent::subagent::SubAgentStatus;
use crate::runtime::task_broker::TaskStatus;
use crate::transport::tui::state::DetailOverlay;

use super::engine::{DesktopCommand, EngineHandle};
use super::snapshot::{ChatSnapshot, ContextLayer, KeySource};
use super::theme;

/// Collapsible right-rail sections, in display order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PanelSection {
    Tasks,
    Tools,
    Context,
    Memory,
    Route,
    Activity,
}

impl PanelSection {
    pub const ALL: [PanelSection; 6] = [
        PanelSection::Tasks,
        PanelSection::Tools,
        PanelSection::Context,
        PanelSection::Memory,
        PanelSection::Route,
        PanelSection::Activity,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PanelSection::Tasks => "任务",
            PanelSection::Tools => "工具",
            PanelSection::Context => "上下文",
            PanelSection::Memory => "记忆",
            PanelSection::Route => "模型与配置",
            PanelSection::Activity => "活动",
        }
    }

    /// Truthful item count for the section badge. `None` means "no count to show".
    pub fn count(self, snap: &ChatSnapshot) -> Option<usize> {
        match self {
            PanelSection::Tasks => {
                let n = snap.tasks.len() + snap.sub_agents.len();
                (n > 0).then_some(n)
            }
            PanelSection::Tools => (!snap.skills.is_empty()).then_some(snap.skills.len()),
            PanelSection::Context => {
                let n = snap.context.stable.items.len()
                    + snap.context.prefix.items.len()
                    + snap.context.working.items.len();
                (n > 0).then_some(n)
            }
            PanelSection::Memory => {
                (!snap.memory.records.is_empty()).then_some(snap.memory.records.len())
            }
            PanelSection::Route => Some(snap.model_route.available.len()),
            PanelSection::Activity => (!snap.activity.is_empty()).then_some(snap.activity.len()),
        }
    }
}

/// Render the body of one collapsible section.
pub fn render_body(
    section: PanelSection,
    snap: &ChatSnapshot,
    engine: &EngineHandle,
    cx: &mut App,
) -> AnyElement {
    match section {
        PanelSection::Tasks => render_tasks(snap, cx).into_any_element(),
        PanelSection::Tools => render_tools(snap, cx).into_any_element(),
        PanelSection::Context => render_context(snap, cx).into_any_element(),
        PanelSection::Memory => render_memory(snap, cx).into_any_element(),
        PanelSection::Route => render_route(snap, engine, cx).into_any_element(),
        PanelSection::Activity => render_activity(snap, cx).into_any_element(),
    }
}

fn render_tasks(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    v_flex().gap_3().children([
        render_sub_agents(snap, cx).into_any_element(),
        render_task_list(snap, cx).into_any_element(),
    ])
}

fn render_sub_agents(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.sub_agents.is_empty() {
        return div().into_any_element();
    }
    v_flex()
        .gap_2()
        .children(snap.sub_agents.iter().map(|agent| {
            let color = match agent.status {
                SubAgentStatus::Running | SubAgentStatus::Spawning => theme::live(),
                SubAgentStatus::Done => theme::success(),
                SubAgentStatus::Failed => theme::error(),
                SubAgentStatus::Aborted => theme::warning(),
            };
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().size_2().rounded_full().bg(color))
                        .child(div().text_sm().child(agent.label.clone())),
                )
                .when_some(agent.last_text.clone(), |el, text| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(text),
                    )
                })
        }))
        .into_any_element()
}

fn render_task_list(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.tasks.is_empty() {
        return empty("暂无后台任务", cx).into_any_element();
    }
    v_flex()
        .gap_2()
        .children(snap.tasks.iter().map(|task| {
            let color = match task.status {
                TaskStatus::Pending | TaskStatus::Running => theme::live(),
                TaskStatus::Completed => theme::success(),
                TaskStatus::Failed => theme::error(),
            };
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().size_2().rounded_full().bg(color))
                        .child(div().text_sm().child(task.label.clone())),
                )
                .when_some(task.progress.clone(), |el, progress| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(progress),
                    )
                })
        }))
        .into_any_element()
}

fn render_tools(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.skills.is_empty() {
        return empty("暂无工具/技能；输入 /tools 查看", cx).into_any_element();
    }
    v_flex()
        .gap_2()
        .children(snap.skills.iter().map(|skill| {
            v_flex()
                .gap_0p5()
                .child(div().text_sm().child(skill.name.clone()))
                .when(!skill.preview.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(skill.preview.clone()),
                    )
                })
        }))
        .into_any_element()
}

fn render_context(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    // Display order follows the backend's real layering: L1 hot model window
    // (stable), L2 working-context snapshot (working), L3 MMDB history (prefix).
    // Titles/data still come from the backend; order only.
    v_flex()
        .gap_3()
        .child(render_layer(&snap.context.stable, cx))
        .child(render_layer(&snap.context.working, cx))
        .child(render_layer(&snap.context.prefix, cx))
}

fn render_layer(layer: &ContextLayer, cx: &mut App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(theme::text_secondary())
                        .child(layer.title),
                )
                .when(layer.provided, |row| {
                    row.child(
                        div()
                            .px_1()
                            .rounded(px(4.))
                            .bg(theme::overlay())
                            .text_xs()
                            .text_color(theme::live())
                            .child("已装载"),
                    )
                })
                .when_some(layer.watermark.clone(), |row, mark| {
                    row.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(mark),
                    )
                }),
        )
        .when_some(layer.note.clone(), |el, note| {
            el.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(note),
            )
        })
        .when(layer.items.is_empty(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme::text_ghost())
                    .child("（空）"),
            )
        })
        .children(layer.items.iter().map(|item| {
            h_flex()
                .gap_2()
                .items_baseline()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::text())
                        .child(item.label.clone()),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(item.detail.clone()),
                )
        }))
}

fn render_memory(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    v_flex()
        .gap_2()
        .when_some(snap.memory.note.clone(), |el, note| {
            el.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(note),
            )
        })
        .when(snap.memory.records.is_empty(), |el| {
            el.child(empty("暂无记忆；输入 /memory 可召回", cx))
        })
        .children(snap.memory.records.iter().map(|record| {
            v_flex()
                .gap_0p5()
                .child(div().text_sm().child(record.label.clone()))
                .when(!record.preview.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(record.preview.clone()),
                    )
                })
        }))
}

fn render_route(snap: &ChatSnapshot, engine: &EngineHandle, cx: &mut App) -> impl IntoElement {
    let route = &snap.model_route;
    let current = format!("{}/{}", route.provider, route.model);
    v_flex()
        .gap_2()
        .child(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .justify_between()
                        .child(div().text_sm().font_medium().child("当前模型"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(key_source_label(route.key_source)),
                        ),
                )
                .child(div().text_sm().text_color(theme::accent()).child(current)),
        )
        .when_some(snap.cache.input_tokens, |el, input| {
            let cached = snap.cache.cached_input_tokens.unwrap_or(0);
            el.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("上下文 {} tokens（缓存 {}）", input, cached)),
            )
        })
        .child(
            div()
                .text_xs()
                .text_color(theme::text_ghost())
                .child("可用模型（点击切换）"),
        )
        .children(route.available.iter().map(|option| {
            let label = format!("{}/{}", option.provider, option.model);
            let active = option.provider == route.provider && option.model == route.model;
            let provider = option.provider.clone();
            let model = option.model.clone();
            div()
                .id(format!("route-{provider}-{model}"))
                .w_full()
                .px_2()
                .py_1()
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_between()
                .when(active, |row| row.bg(theme::overlay_strong()))
                .hover(|row| row.bg(theme::overlay()))
                .on_click({
                    let engine = engine.clone();
                    move |_, _, _| {
                        engine.send(DesktopCommand::SelectModelRoute {
                            provider: provider.clone(),
                            model: model.clone(),
                        });
                    }
                })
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
                        .child(label),
                )
                .when(active, |row| {
                    row.child(div().size_2().rounded_full().bg(theme::accent()))
                })
        }))
}

fn key_source_label(source: KeySource) -> &'static str {
    match source {
        KeySource::None => "无密钥",
        KeySource::Env => "环境变量",
        KeySource::Config => "配置文件",
        KeySource::Subscription => "订阅",
    }
}

fn render_activity(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.activity.is_empty() {
        return empty("暂无活动", cx).into_any_element();
    }
    v_flex()
        .gap_1()
        .children(snap.activity.iter().rev().take(24).map(|line| {
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(line.clone())
        }))
        .into_any_element()
}

fn empty(label: &'static str, cx: &mut App) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(label)
}

pub fn render_overlay(
    detail: &DetailOverlay,
    engine: EngineHandle,
    cx: &mut App,
) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(cx.theme().background.opacity(0.55))
        .child(
            v_flex()
                .w(px(640.))
                .max_h(px(520.))
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().popover)
                .child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(div().font_medium().child(detail.title.clone()))
                        .child(
                            Button::new("close-detail")
                                .ghost()
                                .icon(IconName::Close)
                                .on_click(move |_, _, _| {
                                    engine.send(DesktopCommand::CloseDetail);
                                }),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .p_4()
                        .overflow_y_scrollbar()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_sm()
                        .child(detail.body.clone()),
                ),
        )
}
