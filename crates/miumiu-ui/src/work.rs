//! Work-list navigation, version review and native confirmations.
use super::{column, label, muted};
use nsh_base::{alert_dialog, h_resizable, resizable_panel, SelectItem, SelectValue};
use nsh_core::prelude::*;

pub fn split(list: AnyElement, review: AnyElement) -> AnyElement {
    h_resizable()
        .handle_class("w-px bg-border group-active:bg-primary")
        .flex_1()
        .min_h_0()
        .child(
            resizable_panel()
                .size(px(308.))
                .size_range(px(224.)..px(504.))
                .child(list),
        )
        .child(resizable_panel().child(review))
        .into_element()
}

pub fn choice(
    label_text: &'static str,
    labels: Vec<&'static str>,
    selected: usize,
    pick: impl Fn(usize) + 'static,
) -> AnyElement {
    let value = selected.to_string();
    nsh_base::select()
        .accessibility_label(label_text)
        .items(
            labels
                .iter()
                .enumerate()
                .map(|(i, name)| SelectItem::new(i.to_string(), *name))
                .collect::<Vec<_>>(),
        )
        .value(SelectValue::Controlled(Some(value.into())))
        .trigger(
            super::toolbar()
                .child(label(labels[selected]))
                .child(muted("▾")),
        )
        .popup_class("bg-background border border-border rounded-md")
        .item_class("px-3 py-2 text-foreground focus:bg-muted")
        .on_change(move |v: &Option<SharedString>| {
            if let Some(index) = v.as_ref().and_then(|v| v.as_str().parse().ok()) {
                pick(index);
            }
        })
        .into_element()
}

pub fn tabs<T: Copy + Eq + 'static>(
    items: impl IntoIterator<Item = (T, &'static str)>,
    current: T,
    select: impl Fn(T) + Copy + 'static,
) -> AnyElement {
    nsh_base::tabs()
        .flex_row()
        .gap_2()
        .child(items.into_iter().map(|(value, name)| {
            let selected = value == current;
            nsh_base::tab()
                .selected(selected)
                .px_3()
                .py_2()
                .bg(if selected {
                    rgb(0x303030)
                } else {
                    rgb(crate::CANVAS)
                })
                .on_press(move || select(value))
                .child(label(name))
        }))
        .into_element()
}

pub fn editor(value: String, change: impl Fn(&str) + 'static) -> Input {
    super::input("补充资料或回答问题")
        .test_id("work-answer")
        .multiline(true)
        .min_h(px(68.))
        .default_value(value)
        .on_change(change)
}

pub fn entries(
    count: impl IntoReactive<usize>,
    keys: impl Fn() -> Vec<String> + 'static,
    row: impl Fn(Position) -> AnyElement + 'static,
) -> AnyElement {
    let list = virtual_list(count, row)
        .keys(keys)
        .estimated_item_size(px(58.))
        .empty(super::inset().child(muted("当前页没有条目")))
        .flex_1()
        .min_h_0();
    nsh_base::toolbar()
        .axis(nsh_core::geometry::Axis::Vertical)
        .accessibility_label("列表")
        .flex_1()
        .min_h_0()
        .child(list)
        .into_element()
}

pub fn entry(
    name: String,
    subtitle: String,
    selected: bool,
    pick: impl Fn() + 'static,
) -> AnyElement {
    nsh_base::button()
        .accessibility_label(format!("{name}，{subtitle}"))
        .selected(selected)
        .bg(if selected {
            rgb(0x303030)
        } else {
            rgb(crate::CANVAS)
        })
        .hover(|s| s.bg(rgb(0x292929)))
        .active(|s| s.opacity(0.8))
        .px_3()
        .py_2()
        .on_press(pick)
        .child(
            column()
                .child(label(name).number_of_lines(1))
                .child(muted(subtitle).number_of_lines(1)),
        )
        .into_element()
}

pub async fn confirm(
    title: String,
    description: &'static str,
    ok: &'static str,
    cancel: &'static str,
) -> Result<bool, String> {
    Ok(alert_dialog()
        .title(title)
        .description(description)
        .cancel("cancel", cancel)
        .destructive("confirm", ok)
        .close_on_escape(true)
        .show()
        .await?
        .action
        .as_deref()
        == Some("confirm"))
}

pub fn hint(control: impl IntoElement, reason: String) -> AnyElement {
    view()
        .tooltip(super::toolbar().child(label(reason)))
        .child(control)
        .into_element()
}

/// The inbox owns the reminder; dismissing this overlay only closes its preview.
pub fn notice(
    title: String,
    summary: String,
    open: impl Fn() + 'static,
    close: impl Fn() + Copy + 'static,
) -> AnyElement {
    let message = format!("{title}，{summary}");
    let toast = nsh_base::toast()
        .accessibility_label(message)
        .transition_status(nsh_base::ToastTransitionStatus::Present)
        .on_dismiss_request(close)
        .child(
            super::inset()
                .bg(rgb(0x292929))
                .rounded_md()
                .child(label(title))
                .child(
                    super::row()
                        .child(super::button(summary, open))
                        .child(super::button("关闭", close)),
                ),
        );
    overlay()
        .right(px(16.))
        .bottom(px(16.))
        .pointer_events(PointerEvents::BoxNone)
        .child(
            nsh_base::toast_stack()
                .placement(nsh_base::Anchor::BottomRight)
                .on_cancel(close)
                .w(px(300.))
                .child(toast),
        )
        .into_element()
}
