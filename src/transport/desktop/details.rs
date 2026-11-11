use crate::llm::registry::KeySource;
use miumiu_ui as ui;
use nsh_core::prelude::*;

#[derive(Clone, PartialEq)]
pub(crate) struct DetailOverlay {
    pub title: String,
    pub body: String,
}

use super::snapshot::ChatSnapshot;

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

pub(super) fn render_body(
    panel: Panel,
    snap: &ChatSnapshot,
    select: impl Fn(String, String) + Copy + 'static,
) -> AnyElement {
    let mut contents = ui::column();
    match panel {
        Panel::Tasks => {
            if snap.sub_agents.is_empty() {
                contents = contents.child(ui::muted("没有子代理"));
            }
            for agent in snap.sub_agents.iter() {
                contents = contents
                    .child(ui::label(format!("{} · {:?}", agent.label, agent.status)))
                    .child(agent.last_text.clone().map(ui::muted));
            }
            if snap.tasks.is_empty() {
                contents = contents.child(ui::muted("没有后台任务"));
            }
            for task in snap.tasks.iter() {
                contents = contents
                    .child(ui::label(format!("{} · {:?}", task.label, task.status)))
                    .child(task.progress.clone().map(ui::muted));
            }
        }
        Panel::Tools => {
            if snap.tools.is_empty() {
                contents = contents.child(ui::muted("当前会话没有可用工具"));
            }
            contents = contents
                .child(
                    snap.tools
                        .iter()
                        .cloned()
                        .map(ui::label)
                        .collect::<Vec<_>>(),
                )
                .child(
                    snap.skills
                        .iter()
                        .map(|s| ui::muted(format!("技能 · {}", s.name)))
                        .collect::<Vec<_>>(),
                );
        }
        Panel::Context => {
            contents = contents
                .child(ui::muted("L1 模型窗口 · 服务未公开快照"))
                .child(ui::label("L2 最近回合的工作上下文"))
                .child(panel_rows(
                    &snap.working_context,
                    "此回合暂未提供工作上下文",
                ))
                .child(ui::label("L3 会话历史"))
                .child(panel_rows(&snap.context_history, "本会话暂无原始历史"));
        }
        Panel::Memory => {
            contents = if snap.memory_query.is_empty() {
                contents.child(ui::muted("输入关键词，按回车查询"))
            } else {
                contents
                    .child(ui::label(format!("查询 · {}", snap.memory_query)))
                    .child(panel_rows(&snap.memory, "没有匹配的记忆"))
            };
        }
        Panel::Models => {
            contents = contents
                .child(ui::label(
                    snap.active_model.as_deref().unwrap_or("尚未选择模型"),
                ))
                .child(ui::muted(snap.usage.as_ref().map_or_else(
                    || "当前会话尚未收到用量报告".into(),
                    |u| {
                        format!(
                            "输入 {} tokens · {}",
                            u.input_tokens,
                            u.cached_input_tokens.map_or_else(
                                || "缓存用量未报告".into(),
                                |n| format!("缓存命中 {n} tokens")
                            )
                        )
                    },
                )));
            if snap.providers.is_empty() {
                contents = contents.child(ui::muted("尚无模型供应商"));
            }
            for provider in snap.providers.iter() {
                let source = match provider.key_source {
                    KeySource::Env(_) => "环境变量",
                    KeySource::None => "未配置密钥",
                    KeySource::Config => "配置文件",
                    KeySource::Subscription => "订阅",
                };
                contents = contents.child(ui::muted(format!(
                    "{} · {source} · {} 个模型",
                    provider.id.as_route_name(),
                    provider.model_count
                )));
            }
            for m in snap.models.iter().filter(|m| m.selectable) {
                let provider = m.info.provider.as_route_name().to_owned();
                let model = m.info.id.clone();
                let label = format!("{provider}/{model}");
                let active = snap.active_model.as_deref() == Some(&label);
                contents = contents.child(
                    ui::button(label, move || select(provider.clone(), model.clone()))
                        .selected(active),
                );
            }
        }
        Panel::Activity => {
            if snap.activity.is_empty() {
                contents = contents.child(ui::muted("尚无活动"));
            }
            contents = contents.child(
                snap.activity
                    .iter()
                    .rev()
                    .take(24)
                    .cloned()
                    .map(ui::muted)
                    .collect::<Vec<_>>(),
            );
        }
    }
    contents.into_element()
}
fn panel_rows(data: &super::snapshot::PanelData, empty: &str) -> AnyElement {
    use super::snapshot::PanelData;
    match data {
        PanelData::Ready(rows) if !rows.is_empty() => ui::column()
            .child(rows.iter().cloned().map(ui::label).collect::<Vec<_>>())
            .into_element(),
        PanelData::Ready(_) => ui::muted(empty).into_element(),
        PanelData::Unloaded => ui::muted("点击刷新以读取").into_element(),
        PanelData::Loading(_) => ui::muted("正在读取…").into_element(),
        PanelData::Failed(err) => ui::error(err).into_element(),
    }
}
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
