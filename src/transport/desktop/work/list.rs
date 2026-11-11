//! Virtualized, identity-keyed work and inbox rows.
use super::{client::WorkCommand, labels, view::Controller};
use crate::work::*;
use miumiu_ui as ui;
use nsh_core::prelude::*;

pub(super) fn list(ui: Controller, notices: bool) -> AnyElement {
    let ids = move || {
        ui.revision.get();
        ui.model.with(|w| {
            if notices {
                w.state
                    .notifications
                    .iter()
                    .flat_map(|p| p.page.items.iter().map(|n| n.id.to_string()))
                    .collect::<Vec<_>>()
            } else {
                w.state
                    .pages
                    .iter()
                    .flat_map(|p| p.items.iter().map(|v| v.work_id.to_string()))
                    .collect()
            }
        })
    };
    let rows = ui::work::entries(
        move || ids().len(),
        ids,
        move |at| {
            dynamic(move || {
                ui.revision.get();
                let ix = at.index();
                ui.model.with(|w| {
                    if notices {
                        if let Some((page, n)) = w
                            .state
                            .notifications
                            .as_ref()
                            .and_then(|p| p.page.items.get(ix).map(|n| (p, n)))
                        {
                            let n = n.clone();
                            let binding = WorkStoreBinding::from(&page.sync);
                            let name = page
                                .goals
                                .get(&n.work_id)
                                .cloned()
                                .unwrap_or_else(|| "工作通知".into());
                            let subtitle = format!(
                                "{} · {}",
                                labels::notification(&n),
                                labels::time(n.created_at_ms)
                            );
                            let mut row =
                                ui::row().child(ui::work::entry(name, subtitle, false, {
                                    let n = n.clone();
                                    let binding = binding.clone();
                                    move || ui.notice(n.clone(), binding.clone())
                                }));
                            if n.read_at_ms.is_none() {
                                row = row.child(ui::button("标记已读", move || {
                                    ui.send(WorkCommand::Read {
                                        request: ReadNotifications::Ids { ids: vec![n.id] },
                                        binding: binding.clone(),
                                    })
                                }));
                            }
                            return row.into_element();
                        }
                    } else if let Some(v) = w.state.pages.iter().flat_map(|p| &p.items).nth(ix) {
                        let id = v.work_id;
                        let name = if v.goal.unavailable.is_some() {
                            "工作目标暂时不可读取".into()
                        } else {
                            v.goal.text.clone()
                        };
                        let subtitle = format!(
                            "{}{} · {}",
                            labels::phase(v.phase),
                            if v.stop_requested {
                                " · 正在停止"
                            } else {
                                ""
                            },
                            labels::time(v.updated_at_ms)
                        );
                        return ui::work::entry(
                            name,
                            subtitle,
                            w.seen.as_ref().is_some_and(|d| d.view.work_id == id),
                            move || ui.update(|w| w.select(id)),
                        );
                    }
                    view().into_element()
                })
            })
        },
    );
    ui::page()
        .child(ui.region(move |w| {
            if notices {
                let unread = w.state.unread_only;
                let mut bar = ui::toolbar()
                    .child(ui::title(format!(
                        "通知 · {} 条未读",
                        w.state.notifications.as_ref().map_or(0, |p| p.unread_count)
                    )))
                    .child(ui::button(
                        if unread { "显示全部" } else { "仅未读" },
                        move || {
                            ui.send(WorkCommand::Notifications {
                                unread: !unread,
                                after: None,
                            })
                        },
                    ));
                if let Some(p) = &w.state.notifications {
                    let high_water = p.high_water;
                    let binding = WorkStoreBinding::from(&p.sync);
                    bar = bar.child(
                        ui::button("全部标记已读", move || {
                            ui.send(WorkCommand::Read {
                                request: ReadNotifications::Through { high_water },
                                binding: binding.clone(),
                            })
                        })
                        .disabled(p.unread_count == 0),
                    );
                }
                bar.into_element()
            } else {
                let phase = w.state.phase;
                let index = labels::PHASES.iter().position(|p| *p == phase).unwrap_or(0);
                ui::toolbar()
                    .child(ui::work::choice(
                        "工作状态",
                        labels::PHASES
                            .iter()
                            .map(|p| p.map_or("全部工作", labels::phase))
                            .collect(),
                        index,
                        move |ix| ui.send(WorkCommand::Filter(labels::PHASES[ix])),
                    ))
                    .child(
                        ui::button(
                            if w.form.is_some() {
                                "继续编辑…"
                            } else {
                                "创建工作…"
                            },
                            move || ui.update(|w| w.open_form(None)),
                        )
                        .disabled(
                            !w.state.connected || !w.state.available || w.state.identity_changed,
                        ),
                    )
                    .into_element()
            }
        }))
        .child(rows)
        .child(ui.region(move |w| {
            if notices {
                let unread = w.state.unread_only;
                let next = w
                    .state
                    .notifications
                    .as_ref()
                    .and_then(|p| p.page.next.clone());
                let no_next = next.is_none();
                ui::toolbar()
                    .child(ui::button("回到开头", move || {
                        ui.send(WorkCommand::Notifications {
                            unread,
                            after: None,
                        })
                    }))
                    .child(
                        ui::button("下一页", move || {
                            ui.send(WorkCommand::Notifications {
                                unread,
                                after: next.clone(),
                            })
                        })
                        .disabled(no_next),
                    )
                    .into_element()
            } else {
                ui::toolbar()
                    .child(ui::button("刷新", move || ui.send(WorkCommand::Refresh)))
                    .child(
                        ui::button("加载更多", move || ui.send(WorkCommand::NextList))
                            .disabled(w.state.pages.back().is_none_or(|p| p.next.is_none())),
                    )
                    .into_element()
            }
        }))
        .into_element()
}
