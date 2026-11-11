//! MiuMiu's graphite palette and styled NSH elements. Screens supply data and actions.
pub mod chat;
pub mod form;
pub mod work;

use nsh_core::prelude::*;

const CANVAS: u32 = 0x1a1a1a;
const RAIL: u32 = 0x181818;
const SURFACE: u32 = 0x232323;
const TEXT: u32 = 0xe2e2e2;
const MUTED: u32 = 0xa3a3a3;
const ACCENT: u32 = 0xe2795b;

pub fn row() -> View {
    view().flex_row().items_center().gap_2()
}

pub fn column() -> View {
    view().gap_2()
}

pub fn page() -> View {
    column().flex_1().min_h_0().min_w_0().bg(rgb(CANVAS))
}

pub fn inset() -> View {
    column().p_4().gap_3()
}

pub fn toolbar() -> View {
    row().flex_wrap().px_4().py_2().bg(rgb(SURFACE))
}

pub fn sidebar() -> View {
    column().w(px(230.)).h_full().p_3().bg(rgb(RAIL))
}

pub fn title(value: impl Into<String>) -> Text {
    text(value.into())
        .text_lg()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT))
}

pub fn label(value: impl Into<String>) -> Text {
    text(value.into()).text_sm().text_color(rgb(TEXT))
}

pub fn muted(value: impl Into<String>) -> Text {
    text(value.into()).text_sm().text_color(rgb(MUTED))
}

pub fn error(value: impl Into<String>) -> Text {
    text(value.into()).text_sm().text_color(rgb(0xe2726a))
}

pub fn button(label: impl Into<String>, action: impl Fn() + 'static) -> nsh_base::ButtonElement {
    let label = label.into();
    nsh_base::button()
        .accessibility_label(label.clone())
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(transparent_black())
        .bg(rgb(0x303030))
        .selected_style(|s| s.border_color(rgb(ACCENT)))
        .disabled_style(|s| s.opacity(0.48))
        .hover(|s| s.bg(rgb(0x414141)))
        .active(|s| s.opacity(0.75))
        .focus(|s| s.border_color(rgb(ACCENT)))
        .on_press(action)
        .child(self::label(label))
}

pub fn input(placeholder: impl Into<String>) -> nsh_base::Input {
    let hint = placeholder.into();
    nsh_base::input()
        .placeholder(hint.clone())
        .label(hint)
        .text_sm()
        .text_color(rgb(TEXT))
        .placeholder_color(rgb(MUTED))
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgb(0x494949))
        .focus(|s| s.border_color(rgb(ACCENT)))
        .rounded_md()
        .px_3()
        .py_2()
        .min_h(px(36.))
}

pub fn markdown(value: String) -> nsh_base::TextViewElement {
    nsh_base::text_view()
        .markdown(value)
        .selectable(true)
        .text_sm()
        .text_color(rgb(TEXT))
}

pub fn scroller() -> nsh_core::element::Scroll {
    scroll().flex_1().min_h_0()
}

pub fn nav_bar() -> nsh_base::TabsElement {
    nsh_base::tabs()
        .flex_row()
        .items_center()
        .gap_1()
        .px_3()
        .py_2()
        .bg(rgb(RAIL))
}

pub fn nav_tab(
    name: impl Fn() -> String + 'static,
    selected: impl Fn() -> bool + Copy + 'static,
    activate: impl Fn() + 'static,
) -> nsh_base::TabElement {
    nsh_base::tab()
        .selected(selected)
        .rounded_md()
        .px_3()
        .py_2()
        .bg(move || if selected() { rgb(0x383838) } else { rgb(RAIL) })
        .hover(|s| s.bg(rgb(0x303030)))
        .active(|s| s.opacity(0.75))
        .on_press(activate)
        .child(
            text(name)
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT)),
        )
}
