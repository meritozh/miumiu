use super::details::block_text;
use crate::transport::timeline::{MessageRole, TimelineBlock, TimelineBlockKind};
use miumiu_ui::{self as ui, chat};
use nsh_core::prelude::*;

pub(super) fn render(
    block: &TimelineBlock,
    selected: bool,
    expanded: bool,
    select: impl Fn() + 'static,
    toggle: impl Fn() + 'static,
) -> AnyElement {
    use TimelineBlockKind::*;
    let mut row = chat::message(selected).on_press(select);
    if block.is_collapsible() {
        row = row.child(ui::button(
            format!("{} {}", if expanded { "▾" } else { "▸" }, block.summary()),
            toggle,
        ));
    }
    if expanded {
        let body = match &block.kind {
            Message {
                text,
                role: MessageRole::User,
            } => chat::user_text(text.clone()).into_element(),
            Message {
                text,
                role: MessageRole::Assistant,
            } => ui::markdown(text.clone()).into_element(),
            TurnError { text }
            | Notice {
                level: crate::runtime::conversation::NoticeLevel::Error,
                text,
            } => ui::error(text).selectable(true).into_element(),
            Notice { text, .. } => ui::muted(text).selectable(true).into_element(),
            Activity { .. } | Command { .. } | Workflow { .. } => {
                ui::label(block_text(block)).selectable(true).into_element()
            }
        };
        row = row.child(body);
    }
    row.into_element()
}
