//! Bounded reads from the same daemon that owns the selected conversation.
use super::snapshot::PanelQuery;
use crate::{
    daemon::client::DaemonClient,
    memory::system::{MemoryResponse, OperatorMemoryCommand},
    runtime::context::ContextReadRequest,
};
use mmdb::context::{HistoryKind, HistoryPage};

pub(super) async fn read(
    client: &DaemonClient,
    session: &str,
    run: Option<&str>,
    query: PanelQuery,
    memory_query: &str,
) -> anyhow::Result<Vec<String>> {
    match query {
        PanelQuery::Working => {
            let Some(run) = run else {
                return Ok(Vec::new());
            };
            let Some(v) = client.read_working_context(session, run).await? else {
                return Ok(Vec::new());
            };
            let mut rows = vec![format!("版本 {} · {} 个来源", v.revision, v.source_count)];
            if let Some(goal) = v.goal {
                rows.push(format!("目标 · {goal}"));
            }
            for (label, values) in [
                ("约束", v.constraints),
                ("计划", v.plan),
                ("进展", v.progress),
            ] {
                for value in values {
                    rows.push(format!("{label} · {value}"));
                }
            }
            if let Some(d) = v.latest_dispatch {
                rows.push(format!(
                    "最近一次派发 · {} · 输入估计 {} tokens",
                    d.status, d.estimated_input_tokens
                ));
                if let Some(actual) = d.provider_input_tokens {
                    rows.push(format!("供应商输入 {actual} tokens"));
                }
                if let Some(ttft) = d.ttft_ms {
                    rows.push(format!("首个 token · {ttft} ms"));
                }
                if let Some(delta) = d.candidate_delta_tokens {
                    rows.push(format!("候选提示差量 {delta:+} tokens"));
                }
            }
            Ok(rows)
        }
        PanelQuery::History => {
            let value = client
                .read_context(&ContextReadRequest::History {
                    session: session.into(),
                    after: 0,
                    limit: 20,
                })
                .await?;
            let page: HistoryPage = serde_json::from_value(value)?;
            let mut rows = Vec::new();
            for record in page.entries {
                let h = record
                    .history
                    .ok_or_else(|| anyhow::anyhow!("历史记录缺少事件标识"))?;
                let kind = match h.kind {
                    HistoryKind::UserMessage => "用户消息".into(),
                    HistoryKind::AssistantMessage => "助手消息".into(),
                    HistoryKind::AssistantStarted { .. } => "回复开始".into(),
                    HistoryKind::AssistantFragment { ordinal, .. } => {
                        format!("回复片段 {}", ordinal)
                    }
                    HistoryKind::AssistantTerminal { .. } => "回复结束".into(),
                    HistoryKind::ToolCall { tool_name, .. } => format!("调用 {tool_name}"),
                    HistoryKind::ToolResult { .. } => "工具结果".into(),
                    HistoryKind::Notice => "记录".into(),
                };
                rows.push(format!(
                    "#{}  {kind} · {} B",
                    h.sequence, record.payload.bytes
                ));
            }
            if page.next_sequence.is_some() {
                rows.push("仅显示前 20 条记录".into());
            }
            Ok(rows)
        }
        PanelQuery::Memory => {
            let result = client
                .execute_memory(&OperatorMemoryCommand::Recall {
                    query: memory_query.to_owned(),
                    limit: 20,
                })
                .await?;
            let MemoryResponse::Recall { batch } = result else {
                anyhow::bail!("服务返回了不匹配的记忆响应")
            };
            Ok(batch
                .citations
                .into_iter()
                .map(|c| {
                    format!(
                        "{:?} · v{}\n{}",
                        c.scope,
                        c.revision,
                        c.text.chars().take(160).collect::<String>()
                    )
                })
                .collect())
        }
    }
}
