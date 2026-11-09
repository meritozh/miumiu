use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, IconName, StyledExt as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, IntoElement, ParentElement as _, Styled,
};

use crate::agent::subagent::SubAgentStatus;
use crate::llm::registry::KeySource;
use crate::runtime::task_broker::TaskStatus;
pub(crate) struct DetailOverlay {
    pub title: String,
    pub body: String,
}

use super::snapshot::ChatSnapshot;
use super::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Panel {
    Tasks,
    Tools,
    Context,
    Memory,
    Models,
    Activity,
}
impl Panel {
    pub const ALL: [Self; 6] = [
        Self::Tasks,
        Self::Tools,
        Self::Context,
        Self::Memory,
        Self::Models,
        Self::Activity,
    ];
    pub fn title(self) -> &'static str {
        match self {
            Self::Tasks => "任务与子代理",
            Self::Tools => "工具与技能",
            Self::Context => "上下文",
            Self::Memory => "记忆",
            Self::Models => "模型与配置",
            Self::Activity => "活动",
        }
    }
    pub fn query(self) -> Option<super::snapshot::PanelQuery> {
        match self {
            Self::Context => Some(super::snapshot::PanelQuery::History),
            Self::Memory => Some(super::snapshot::PanelQuery::Memory),
            _ => None,
        }
    }
}
pub(super) type RouteSelection = std::rc::Rc<dyn Fn(String, String, &mut App)>;
pub(super) fn render_body(
    panel: Panel,
    snap: &ChatSnapshot,
    select_route: RouteSelection,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    match panel {
        Panel::Tasks => v_flex()
            .gap_2()
            .child(render_sub_agents(snap, cx))
            .child(render_tasks(snap, cx))
            .into_any_element(),
        Panel::Tools => v_flex()
            .gap_1()
            .children(snap.tools.iter().map(|t| div().text_sm().child(t.clone())))
            .when(snap.tools.is_empty(), |el| {
                el.child(empty("当前会话没有可用工具", cx))
            })
            .children(
                snap.skills
                    .iter()
                    .map(|s| div().text_xs().child(format!("技能 · {}", s.name))),
            )
            .into_any_element(),
        Panel::Context => v_flex()
            .gap_2()
            .child(div().text_xs().child("L1 模型窗口 · 服务未公开快照"))
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .child("L2 最近回合的工作上下文"),
            )
            .child(panel_rows(
                &snap.working_context,
                "此回合暂未提供工作上下文",
                cx,
            ))
            .child(div().font_medium().text_sm().child("L3 会话历史"))
            .child(panel_rows(&snap.context_history, "本会话暂无原始历史", cx))
            .into_any_element(),
        Panel::Memory => {
            if snap.memory_query.is_empty() {
                empty("输入关键词，按回车查询", cx).into_any_element()
            } else {
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .child(format!("查询 · {}", snap.memory_query)),
                    )
                    .child(panel_rows(&snap.memory, "没有匹配的记忆", cx))
                    .into_any_element()
            }
        }
        Panel::Models => {
            let selected = snap.active_model.as_deref();
            let summary = match &snap.usage {
                Some(u) => format!(
                    "输入 {} tokens · {}",
                    u.input_tokens,
                    u.cached_input_tokens.map_or_else(
                        || "缓存用量未报告".into(),
                        |n| format!("缓存命中 {n} tokens")
                    )
                ),
                None => "当前会话尚未收到用量报告".into(),
            };
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .child(selected.unwrap_or("尚未选择模型").to_owned()),
                )
                .child(div().text_xs().child(summary))
                .child(render_providers(snap, cx))
                .children(snap.models.iter().filter(|m| m.selectable).map(|m| {
                    let provider = m.info.provider.as_route_name().to_string();
                    let model = m.info.id.clone();
                    let label = format!("{provider}/{model}");
                    let active = selected == Some(label.as_str());
                    let select = select_route.clone();
                    Button::new(format!("choose-{label}"))
                        .ghost()
                        .compact()
                        .label(label)
                        .when(active, |b| b.bg(cx.theme().secondary))
                        .on_click(move |_, _, cx| select(provider.clone(), model.clone(), cx))
                }))
                .into_any_element()
        }
        Panel::Activity => render_activity(snap, cx).into_any_element(),
    }
}
fn panel_rows(
    data: &super::snapshot::PanelData,
    empty_text: &'static str,
    cx: &mut App,
) -> impl IntoElement {
    use super::snapshot::PanelData;
    match data {
        PanelData::Ready(rows) if !rows.is_empty() => v_flex()
            .gap_2()
            .children(rows.iter().map(|s| div().text_sm().child(s.clone())))
            .into_any_element(),
        PanelData::Ready(_) => empty(empty_text, cx).into_any_element(),
        PanelData::Unloaded => empty("点击刷新以读取", cx).into_any_element(),
        PanelData::Loading(_) => empty("正在读取…", cx).into_any_element(),
        PanelData::Failed(error) => div()
            .text_xs()
            .text_color(theme::error())
            .child(error.clone())
            .into_any_element(),
    }
}

fn render_sub_agents(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.sub_agents.is_empty() {
        return empty("没有子代理", cx).into_any_element();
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
        return empty("没有后台任务", cx).into_any_element();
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
        return empty("尚无模型供应商", cx).into_any_element();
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
                            "{} · {} 个模型",
                            match provider.key_source {
                                KeySource::None => "未配置密钥",
                                KeySource::Env(_) => "环境变量",
                                KeySource::Config => "配置文件",
                                KeySource::Subscription => "订阅",
                            },
                            provider.model_count
                        )),
                )
        }))
        .into_any_element()
}

fn render_activity(snap: &ChatSnapshot, cx: &mut App) -> impl IntoElement {
    if snap.activity.is_empty() {
        return empty("尚无活动", cx).into_any_element();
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
    close: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut App) + 'static,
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
                                .on_click(close),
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

/// Readable transcript details; raw protocol structs are not UI copy.
pub(super) fn block_text(block: &crate::transport::timeline::TimelineBlock) -> String {
    use crate::{
        runtime::conversation::ConversationItemContent as Item,
        transport::timeline::TimelineBlockKind as Block,
    };
    match &block.kind {
        Block::Message { text, .. } | Block::Notice { text, .. } | Block::TurnError { text } => {
            text.clone()
        }
        Block::Command {
            command,
            output,
            exit_code,
        } => format!(
            "$ {command}\n\n{output}\n\nExit: {}",
            exit_code.map_or("pending".into(), |v| v.to_string())
        ),
        Block::Workflow { name, output } => format!(
            "{name}\n\n{}",
            serde_json::to_string_pretty(output).unwrap_or_default()
        ),
        Block::Activity { items } => items
            .iter()
            .map(|i| match &i.content {
                Item::UserMessage { text }
                | Item::AssistantMessage { text }
                | Item::Reasoning { text }
                | Item::Notice { text, .. } => text.clone(),
                Item::ToolCall {
                    tool_name, summary, ..
                } => format!("{tool_name}\n{summary}"),
                Item::Command {
                    command, output, ..
                } => format!("$ {command}\n{output}"),
                Item::Workflow { name, output } => format!("{name}\n{output}"),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}
