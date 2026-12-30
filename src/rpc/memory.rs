//! Only the composition's granted memory feature may expose owner controls.
//! Operations, expected revisions and citations are interpreted by Kernel.
use super::{invalid, view, wire, Composition, Reply, RpcError};
use crate::kernel::Kernel;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use miumiu_core::profiles::KNOWLEDGE_MEMORY;
use uuid::Uuid;

fn granted(app: &Composition) -> Result<&Kernel, RpcError> {
    if !app.features().contains_feature_id(KNOWLEDGE_MEMORY) {
        return Err(RpcError::Unavailable(
            "knowledge/memory is not enabled".into(),
        ));
    }
    Ok(app.kernel())
}

pub(crate) async fn list(app: &Composition, query: wire::MemoryQuery) -> Reply<wire::MemoryPage> {
    let kernel = granted(app)?;
    let after = query
        .after
        .map(|token| {
            let raw = URL_SAFE_NO_PAD.decode(token).map_err(invalid)?;
            serde_json::from_slice(&raw).map_err(invalid)
        })
        .transpose()?;
    let page = kernel
        .memory_page(query.class, query.review, after, query.limit.unwrap_or(50))
        .await?;
    let next = page
        .next
        .map(|cursor| serde_json::to_vec(&cursor).map(|v| URL_SAFE_NO_PAD.encode(v)))
        .transpose()
        .map_err(super::encoding)?;
    Ok(wire::MemoryPage {
        distillation: app.distillation_state(),
        memories: page.memories.into_iter().map(view::memory).collect(),
        next,
    })
}

pub(crate) async fn detail(app: &Composition, id: Uuid) -> Reply<wire::MemoryDetail> {
    Ok(view::memory_detail(granted(app)?.memory_detail(id).await?))
}

pub(crate) async fn remember(app: &Composition, body: wire::Remember) -> Reply<wire::Memory> {
    let memory = granted(app)?
        .remember(body.operation, body.class, body.scope, body.text)
        .await?;
    Ok(view::memory(memory))
}

pub(crate) async fn confirm(
    app: &Composition,
    id: Uuid,
    body: wire::ConfirmMemory,
) -> Reply<wire::Memory> {
    let memory = granted(app)?
        .confirm(body.operation, id, body.expected_revision, body.text)
        .await?;
    Ok(view::memory(memory))
}

pub(crate) async fn undo_merge(
    app: &Composition,
    id: Uuid,
    body: wire::UndoMerge,
) -> Reply<wire::Memory> {
    let memory = granted(app)?
        .undo_merge(body.operation, id, body.expected_revision)
        .await?;
    Ok(view::memory(memory))
}

pub(crate) async fn revise(app: &Composition, id: Uuid, body: wire::Revise) -> Reply<wire::Memory> {
    let memory = granted(app)?
        .revise(body.operation, id, Some(body.expected_revision), body.text)
        .await?;
    Ok(view::memory(memory))
}

pub(crate) async fn forget(app: &Composition, id: Uuid, body: wire::Forget) -> Reply<wire::Memory> {
    let memory = granted(app)?
        .forget(body.operation, id, Some(body.expected_revision))
        .await?;
    Ok(view::memory(memory))
}

pub(crate) async fn clear(app: &Composition) -> Reply<usize> {
    Ok(granted(app)?.clear_memory().await?)
}
