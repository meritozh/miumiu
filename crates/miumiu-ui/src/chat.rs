//! Presentation of the desktop conversation. Actions and daemon data come from the client.
use crate::{button, column, input, label, muted, row};
use nsh_core::prelude::*;

pub use nsh_base::CommandItem;

pub fn layout() -> View {
    view().flex_row().flex_1().min_h_0().min_w_0()
}

pub fn reading_column() -> View {
    column()
        .w_full()
        .max_w(px(720.))
        .self_center()
        .px_4()
        .py_2()
}

pub fn inspector() -> Scroll {
    scroll().w(px(270.)).h_full().bg(rgb(0x202020)).p_3()
}

pub fn session(
    title: String,
    preview: String,
    selected: bool,
    pick: impl Fn() + 'static,
) -> impl IntoElement {
    nsh_base::button()
        .selected(selected)
        .px_3()
        .py_2()
        .rounded_md()
        .bg(if selected {
            rgb(0x323232)
        } else {
            rgb(crate::RAIL)
        })
        .hover(|s| s.bg(rgb(0x303030)))
        .on_press(pick)
        .child(label(title).number_of_lines(1))
        .child(muted(preview).number_of_lines(1))
}

pub fn composer() -> Input {
    input("给 MiuMiu 发消息")
        .multiline(true)
        .min_h(px(42.))
        .max_h(px(172.))
        .submit_behavior(SubmitBehavior::Submit)
        .test_id("composer")
}

pub fn timeline(
    count: impl IntoReactive<usize>,
    keys: impl Fn() -> Vec<String> + 'static,
    render: impl Fn(Position) -> AnyElement + 'static,
) -> VirtualList {
    virtual_list(count, render)
        .keys(keys)
        .follow_end(px(60.))
        .estimated_item_size(px(74.))
        .empty(reading_column().child(muted("可以开始聊天，也可以交办一项工作。")))
        .flex_1()
        .min_h_0()
}

pub fn message(selected: bool) -> View {
    reading_column().bg(if selected {
        rgb(0x262626)
    } else {
        rgb(crate::CANVAS)
    })
}

pub fn user_text(value: String) -> View {
    view()
        .self_end()
        .max_w(px(520.))
        .rounded_lg()
        .px_3()
        .py_2()
        .bg(rgb(0x282828))
        .child(label(value).selectable(true))
}

pub fn detail(title: String, body: String, close: impl Fn() + Copy + 'static) -> Modal {
    dialog_surface(close).child(
        column()
            .w_full()
            .max_w(px(660.))
            .h(px(420.))
            .max_h(relative(1.0))
            .bg(rgb(crate::SURFACE))
            .p_4()
            .rounded_lg()
            .child(
                row()
                    .justify_between()
                    .child(crate::title(title))
                    .child(button("关闭", close)),
            )
            .child(crate::scroller().child(label(body).selectable(true))),
    )
}

fn dialog_surface(close: impl Fn() + 'static) -> Modal {
    nsh_base::dialog()
        .animation(ModalAnimation::None)
        .on_cancel(close)
        .flex_1()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000088))
        .p_4()
}

pub fn palette(
    items: Vec<CommandItem>,
    select: impl Fn(&SharedString) + 'static,
    close: impl Fn() + Copy + 'static,
) -> Modal {
    dialog_surface(close).child(
        nsh_base::command()
            .items(items)
            .placeholder("搜索命令、模型和技能…")
            .accessibility_label("命令面板")
            .auto_focus(true)
            .w_full()
            .max_w(px(560.))
            .h(px(380.))
            .max_h(relative(1.0))
            .p_3()
            .rounded_lg()
            .bg(rgb(crate::SURFACE))
            .search_bar_class("h-10 mb-2 bg-[#303030] rounded-md")
            .search_class("text-sm text-[#e2e2e2] px-3")
            .list_class("flex-1 min-h-0")
            .item_class("px-3 py-2 text-sm text-[#e2e2e2] focus:bg-[#414141] rounded-md")
            .group_class("px-3 py-1 text-xs text-[#a3a3a3]")
            .on_select(select)
            .on_cancel(close),
    )
}
