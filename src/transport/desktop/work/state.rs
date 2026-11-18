use super::outbox::PendingOperation;
use crate::work::*;
use miumiu_core::WorkId;
use mmdb::context::{PayloadPage, RecordPin};
use std::{collections::VecDeque, sync::Arc};

pub(super) const MAX_LIST_PAGES: usize = 4;
pub(super) const MAX_DETAILS: usize = 4;
pub(super) const PREVIEW_BYTES: usize = 256 * 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordKind {
    Events,
    Inputs,
    Deliveries,
    Cycles,
    Attention,
    Artifacts,
}
impl RecordKind {
    pub fn path(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::Inputs => "inputs",
            Self::Deliveries => "deliveries",
            Self::Cycles => "cycles",
            Self::Attention => "attention",
            Self::Artifacts => "artifacts",
        }
    }
}
#[derive(Clone)]
pub(super) enum HistoryPage {
    Facts(WorkQueryResult),
    Artifacts(Page<ContentRecord>),
}
#[derive(Clone)]
pub(super) struct BodyPreview {
    pub work_id: WorkId,
    pub pin: RecordPin,
    pub start: u64,
    pub bytes: Vec<u8>,
    pub next: Option<u64>,
    pub total: u64,
    pub record: ContentRecord,
}
impl BodyPreview {
    pub fn display_text(&self) -> String {
        let raw = String::from_utf8_lossy(&self.bytes);
        if self.start != 0
            || self.next.is_some()
            || !matches!(&self.record.kind, ContentKind::Artifact { artifact_id, .. } if artifact_id.starts_with("code-"))
        {
            return raw.into_owned();
        }
        render_code_artifact(&raw).unwrap_or_else(|| raw.into_owned())
    }
    pub fn append(&mut self, offset: u64, page: PayloadPage) -> bool {
        if offset != self.start + self.bytes.len() as u64 {
            return false;
        }
        self.bytes.extend(page.bytes);
        if self.bytes.len() > PREVIEW_BYTES {
            let remove = self.bytes.len() - PREVIEW_BYTES;
            self.bytes.drain(..remove);
            self.start += remove as u64;
        }
        self.next = page.next_offset;
        self.total = page.total_bytes;
        true
    }
}

// Preserve the frozen bytes for export. Indented Markdown blocks render all
// checkout-controlled text literally, including embedded fence characters.
fn render_code_artifact(raw: &str) -> Option<String> {
    use std::fmt::Write as _;
    fn block(out: &mut String, label: &str, value: &str) {
        if value.is_empty() {
            return;
        }
        let _ = writeln!(out, "\n**{label}**\n");
        for line in value.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    let artifact: serde_json::Value = serde_json::from_str(raw).ok()?;
    let version = &artifact["version"];
    let mut out = String::new();
    block(&mut out, "版本摘要", version["digest"].as_str()?);
    block(&mut out, "基线", version["base"].as_str()?);
    block(&mut out, "当前提交", version["head"].as_str()?);
    block(&mut out, "相对基线的改动", version["diff"].as_str()?);
    block(&mut out, "暂存的改动", version["staged_diff"].as_str()?);
    for (path, encoded) in version["added_files"].as_object()? {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_str()?)
            .ok()?;
        block(&mut out, "新增文件", path);
        match std::str::from_utf8(&bytes) {
            Ok(text) if !text.contains('\0') => block(&mut out, "内容", text),
            _ => {
                let _ = writeln!(out, "\n二进制文件，共 {} 字节。\n", bytes.len());
            }
        }
    }
    if let Some(check) = artifact["validation"].as_object() {
        block(&mut out, "验证命令", check.get("command")?.as_str()?);
        block(&mut out, "工作目录", check.get("cwd")?.as_str()?);
        let _ = writeln!(
            out,
            "\n退出码 {} · 验证前后版本{}\n",
            check.get("exit_code")?,
            if check.get("before") == check.get("after") {
                "一致"
            } else {
                "有变化"
            }
        );
        block(&mut out, "标准输出", check.get("stdout")?.as_str()?);
        block(&mut out, "标准错误", check.get("stderr")?.as_str()?);
    } else {
        out.push_str("\n此交付没有宿主命令验证回执。\n");
    }
    Some(out)
}
/// The client-owned load identity distinguishes overlapping opens of the same
/// work and revision. The store binding survives projections and reconnects.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SpecRequest {
    pub id: uuid::Uuid,
    pub work: WorkId,
    pub revision: u64,
    pub store: String,
}
#[derive(Clone, Default)]
pub(crate) struct WorkClientState {
    pub(super) revision: u64,
    pub(super) generation: u64,
    pub(super) connected: bool,
    pub(super) available: bool,
    pub(super) unavailable_reason: Option<String>,
    pub(super) error: Option<String>,
    pub(super) sync: Option<WorkSync>,
    pub(super) identity_changed: bool,
    pub(super) phase: Option<WorkPhase>,
    pub(super) pages: VecDeque<Page<WorkSummary>>,
    pub(super) details: VecDeque<Arc<WorkDetail>>,
    pub(super) selected: Option<WorkId>,
    pub(super) notifications: Option<WorkNotifications>,
    pub(super) unread_only: bool,
    pub(super) notice_next: Option<String>,
    pub(super) form_source: Option<(SpecRequest, ResearchSpec)>,
    pub(super) history: Option<(WorkId, RecordKind, HistoryPage)>,
    pub(super) execution: Option<(WorkId, crate::daemon::work_wire::WorkExecutionView)>,
    pub(super) delivery: Option<(WorkId, Delivery)>,
    pub(super) attention: Option<(WorkId, Attention)>,
    pub(super) body: Option<BodyPreview>,
    pub(super) operations: Vec<PendingOperation>,
    pub(super) toast: Option<WorkNotification>,
    pub(super) exporting: bool,
    pub(super) exported: Option<(WorkId, RecordPin, String)>,
    pub(super) loading: bool,
}
impl WorkClientState {
    pub fn exported_path(&self, work: WorkId, pin: &RecordPin) -> Option<&str> {
        self.exported
            .as_ref()
            .filter(|(id, saved, _)| *id == work && saved == pin)
            .map(|(_, _, path)| path.as_str())
    }

    pub fn detail(&self, id: WorkId) -> Option<&Arc<WorkDetail>> {
        self.details.iter().find(|d| d.view.work_id == id)
    }
    pub fn apply_detail(&mut self, detail: WorkDetail) {
        let id = detail.view.work_id;
        if self
            .detail(id)
            .is_some_and(|old| old.view.revision > detail.view.revision)
        {
            return;
        }
        self.details.retain(|d| d.view.work_id != id);
        self.details.push_back(Arc::new(detail));
        while self.details.len() > MAX_DETAILS {
            let ix = self
                .details
                .iter()
                .position(|d| Some(d.view.work_id) != self.selected)
                .unwrap_or(0);
            self.details.remove(ix);
        }
    }
    pub fn reset_projection(&mut self) {
        self.pages.clear();
        self.details.clear();
        self.notifications = None;
        self.form_source = None;
        self.history = None;
        self.execution = None;
        self.delivery = None;
        self.attention = None;
        self.body = None;
        self.toast = None;
    }
}
