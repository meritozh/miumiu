//! Virtual lists retain keyboard/scroll state; rows only name a navigation target.
use super::{labels, view::WorkWorkspace};
use crate::work::*;
use gpui_kit::component::{
    list::{ListDelegate, ListItem, ListState},
    v_flex, ActiveTheme as _, IndexPath,
};
use gpui_kit::{div, App, Context, IntoElement, ParentElement as _, Styled, WeakEntity, Window};
use miumiu_core::WorkId;

#[derive(Clone)]
pub(super) enum Target {
    Work(WorkId),
    Notice(WorkNotification, WorkStoreBinding),
}
#[derive(Clone)]
pub(super) struct Row {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub target: Target,
}
impl Row {
    pub fn work(summary: &WorkSummary) -> Self {
        Self {
            id: summary.work_id.to_string(),
            title: if summary.goal.unavailable.is_some() {
                "工作目标暂时不可读取".into()
            } else {
                summary.goal.text.clone()
            },
            subtitle: format!(
                "{}{} · {}",
                labels::phase(summary.phase),
                if summary.stop_requested {
                    " · 正在停止"
                } else {
                    ""
                },
                labels::time(summary.updated_at_ms)
            ),
            target: Target::Work(summary.work_id),
        }
    }
}
pub(super) struct WorkList {
    pub owner: WeakEntity<WorkWorkspace>,
    pub rows: Vec<Row>,
    selected: Option<String>,
}
impl WorkList {
    pub fn new(owner: WeakEntity<WorkWorkspace>) -> Self {
        Self {
            owner,
            rows: Vec::new(),
            selected: None,
        }
    }
    pub fn selected_row(&self) -> Option<usize> {
        self.selected
            .as_ref()
            .and_then(|id| self.rows.iter().position(|r| &r.id == id))
    }
}
impl ListDelegate for WorkList {
    type Item = ListItem;
    fn items_count(&self, _: usize, _: &App) -> usize {
        self.rows.len()
    }
    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let row = self.rows.get(ix.row)?;
        Some(
            ListItem::new(row.id.clone())
                .accessibility_label(format!("{}，{}", row.title, row.subtitle))
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .py_1()
                        .gap_1()
                        .child(div().w_full().truncate().text_sm().child(row.title.clone()))
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(row.subtitle.clone()),
                        ),
                ),
        )
    }
    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix
            .and_then(|ix| self.rows.get(ix.row))
            .map(|r| r.id.clone());
    }
    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        if let Some(row) = self
            .selected_row()
            .and_then(|ix| self.rows.get(ix))
            .cloned()
        {
            let _ = self.owner.update(cx, |owner, cx| match row.target {
                Target::Work(id) => owner.select(id, window, cx),
                Target::Notice(notice, binding) => owner.open_notice(notice, binding, window, cx),
            });
        }
    }
    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        div()
            .p_4()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("当前页没有条目")
    }
}
