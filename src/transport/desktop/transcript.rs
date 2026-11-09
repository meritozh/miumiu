use std::collections::HashMap;

use gpui_kit::component::{h_flex, text::TextView, v_flex, ActiveTheme as _, StyledExt as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled,
};

use crate::runtime::conversation::{ConversationItemContent, NoticeLevel};
use crate::transport::timeline::{MessageRole, TimelineBlock, TimelineBlockKind};

use std::rc::Rc;
#[derive(Clone)]
pub(crate) enum RowAction {
    Select(String),
    Toggle(String),
}
pub(crate) type RowCallback = Rc<dyn Fn(RowAction, &mut gpui_kit::Window, &mut App)>;
use super::theme;

pub fn render_block(
    block: Option<&TimelineBlock>,
    selected: Option<&str>,
    overrides: &HashMap<String, bool>,
    all_operational_expanded: bool,
    thinking_visible: bool,
    callback: RowCallback,
    cx: &mut App,
) -> impl IntoElement {
    let Some(block) = block else {
        return div().into_any_element();
    };
    let key = block.key.clone();
    let selected = selected == Some(block.key.as_str());
    let expanded = block.expanded(overrides, all_operational_expanded, thinking_visible);
    let collapsible = block.is_collapsible();

    let header = block.summary();
    let is_user = matches!(
        block.kind,
        TimelineBlockKind::Message {
            role: MessageRole::User,
            ..
        }
    );
    let body = if expanded {
        render_body(block, cx).into_any_element()
    } else {
        div()
            .text_sm()
            .text_color(theme::text_muted())
            .child(header.clone())
            .into_any_element()
    };

    let key_toggle = key.clone();
    let row = v_flex()
        .id(key.clone())
        .w_full()
        .max_w(px(theme::CONTENT_MAX_WIDTH))
        .mx_auto()
        .px(px(20.))
        .py(px(10.))
        .when(selected, |el| el.bg(theme::overlay()))
        .on_click({
            let callback = callback.clone();
            let key = key.clone();
            move |_, window, cx| callback(RowAction::Select(key.clone()), window, cx)
        });

    if is_user {
        return row
            .child(
                h_flex().w_full().justify_end().child(
                    div()
                        .max_w(px(520.))
                        .px_3()
                        .py_2()
                        .rounded(px(13.))
                        .bg(theme::raised())
                        .text_sm()
                        .text_color(theme::text())
                        .child(body),
                ),
            )
            .into_any_element();
    }

    row.child(
        v_flex()
            .w_full()
            .gap_1()
            .when(
                collapsible
                    || !matches!(
                        block.kind,
                        TimelineBlockKind::Message { .. } | TimelineBlockKind::TurnError { .. }
                    ),
                |col| {
                    col.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(match &block.kind {
                                        TimelineBlockKind::TurnError { .. }
                                        | TimelineBlockKind::Notice {
                                            level: NoticeLevel::Error,
                                            ..
                                        } => theme::error(),
                                        TimelineBlockKind::Notice {
                                            level: NoticeLevel::Warning,
                                            ..
                                        } => theme::warning(),
                                        TimelineBlockKind::Activity { .. } => theme::text_muted(),
                                        _ => theme::text_muted(),
                                    })
                                    .child(header),
                            )
                            .when(collapsible, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!("toggle-{key_toggle}")))
                                        .text_xs()
                                        .text_color(theme::text_ghost())
                                        .child(if expanded { "hide" } else { "show" })
                                        .on_click({
                                            let callback = callback.clone();
                                            move |_, window, cx| {
                                                callback(
                                                    RowAction::Toggle(key_toggle.clone()),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        }),
                                )
                            }),
                    )
                },
            )
            .when(expanded, |col| col.child(body)),
    )
    .into_any_element()
}

fn render_body(block: &TimelineBlock, cx: &mut App) -> impl IntoElement {
    match &block.kind {
        TimelineBlockKind::Message { text, role } => {
            let id = format!("md-{}", block.key);
            match role {
                MessageRole::Assistant => TextView::markdown(id, text.clone())
                    .selectable(true)
                    .into_any_element(),
                MessageRole::User => div()
                    .text_sm()
                    .text_color(theme::text_soft())
                    .child(text.clone())
                    .into_any_element(),
            }
        }
        TimelineBlockKind::Notice { text, .. } | TimelineBlockKind::TurnError { text } => div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(text.clone())
            .into_any_element(),
        TimelineBlockKind::Command {
            command,
            output,
            exit_code,
        } => v_flex()
            .gap_2()
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_sm()
                    .text_color(theme::code())
                    .child(format!("$ {command}")),
            )
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(output.clone()),
            )
            .when_some(*exit_code, |el, code| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(if code == 0 {
                            theme::success()
                        } else {
                            theme::error()
                        })
                        .child(format!("exit {code}")),
                )
            })
            .into_any_element(),
        TimelineBlockKind::Workflow { name, output } => v_flex()
            .gap_1()
            .child(div().text_sm().child(format!("Workflow `{name}`")))
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(output.to_string()),
            )
            .into_any_element(),
        TimelineBlockKind::Activity { items } => v_flex()
            .gap_1()
            .children(items.iter().map(|item| {
                let line = match &item.content {
                    ConversationItemContent::Reasoning { text } => {
                        format!("thinking · {}", first_line(text))
                    }
                    ConversationItemContent::ToolCall {
                        tool_name, summary, ..
                    } => format!("{tool_name} · {summary}"),
                    _ => item.content.content_label(),
                };
                div().text_sm().text_color(theme::text_muted()).child(line)
            }))
            .into_any_element(),
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect()
}

trait ContentLabel {
    fn content_label(&self) -> String;
}

impl ContentLabel for ConversationItemContent {
    fn content_label(&self) -> String {
        match self {
            Self::UserMessage { text } | Self::AssistantMessage { text } => text.clone(),
            Self::Notice { text, .. } => text.clone(),
            _ => String::new(),
        }
    }
}
