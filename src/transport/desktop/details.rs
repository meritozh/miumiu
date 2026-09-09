use gpui::{
    div, prelude::FluentBuilder as _, px, App, InteractiveElement as _, IntoElement,
    ParentElement as _, Styled,
};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, IconName, StyledExt as _,
};

use crate::agent::subagent::SubAgentStatus;
use crate::llm::registry::KeySource;
use crate::runtime::task_broker::TaskStatus;
use crate::transport::tui::state::DetailOverlay;

use super::snapshot::ChatSnapshot;
use super::theme;

pub fn render(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    v_flex()
        .id("runtime-details")
        .size_full()
        .min_h_0()
        .px_3()
        .py_3()
        .gap_3()
        .overflow_y_scrollbar()
        .child(section("Sub-agents", render_sub_agents(snap, cx)))
        .child(section("Tasks", render_tasks(snap, cx)))
        .child(section("Providers", render_providers(snap, cx)))
        .child(section("Activity", render_activity(snap, cx)))
}

fn section(title: &'static str, body: impl IntoElement) -> impl IntoElement {
    v_flex()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_medium()
                .text_color(theme::text_ghost())
                .child(title),
        )
        .child(body)
}

fn render_sub_agents(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.sub_agents.is_empty() {
        return empty("No sub-agents", cx).into_any_element();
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

fn render_tasks(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.tasks.is_empty() {
        return empty("No background tasks", cx).into_any_element();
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

fn render_providers(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.providers.is_empty() {
        return empty("No providers", cx).into_any_element();
    }
    v_flex()
        .gap_2()
        .children(snap.providers.iter().map(|provider| {
            h_flex()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .child(provider.id.as_route_name().to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "{} · {} models",
                            match provider.key_source {
                                KeySource::None => "no key",
                                KeySource::Env(_) => "env",
                                KeySource::Config => "config",
                                KeySource::Subscription => "subscription",
                            },
                            provider.model_count
                        )),
                )
        }))
        .into_any_element()
}

fn render_activity(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.activity.is_empty() {
        return empty("No activity yet", cx).into_any_element();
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

pub fn render_overlay(detail: &DetailOverlay, cx: &mut App) -> impl IntoElement {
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
                                .on_click(|_, _, _| {}),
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
