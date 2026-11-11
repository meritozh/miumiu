//! Shared form controls for first-run configuration and work specifications.
use nsh_core::prelude::*;

pub fn setup_body() -> View {
    super::inset()
        .w_full()
        .max_w(px(560.))
        .self_center()
        .gap_4()
}

pub fn field(label: &'static str, input: Input) -> View {
    super::column()
        .gap_1()
        .child(super::label(label))
        .child(input.label(label))
}

/// Switching visibility only changes the platform editor's secure mode.
pub fn api_key_field(input: Input) -> View {
    let shown = signal(false);
    super::column()
        .child(field(
            "API 密钥",
            input
                .masked(move || !shown.get())
                .auto_correct(false)
                .auto_capitalize(AutoCapitalize::None),
        ))
        .child(checkbox("显示密钥", shown, |_| {}))
}

pub fn multiline(hint: &'static str) -> Input {
    super::input(hint).multiline(true).min_h(px(62.))
}

pub fn checkbox(
    label: &'static str,
    checked: Signal<bool>,
    change: impl Fn(bool) + 'static,
) -> nsh_base::CheckboxElement {
    nsh_base::checkbox()
        .checked(checked)
        .accessibility_label(label)
        .flex_row()
        .items_center()
        .gap_2()
        .py_1()
        .child(
            text(move || if checked.get() { "☑" } else { "☐" })
                .text_lg()
                .text_color(rgb(0xe2e2e2)),
        )
        .child(super::label(label))
        .on_change(move |value: &bool| {
            checked.set(*value);
            change(*value);
        })
}

pub fn row_editor(input: Input, remove: impl Fn() + 'static) -> View {
    super::row()
        .child(input.flex_1())
        .child(super::button("移除", remove))
}
