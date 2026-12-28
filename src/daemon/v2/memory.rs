//! Only the composition's granted memory feature may expose owner controls.
//! Operations, expected revisions and citations are interpreted by Kernel.
use super::{invalid, view, wire, ApiError, App, Reply};
use crate::kernel::{
    memory::{self, MemoryClass},
    Kernel,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use miumiu_core::profiles::KNOWLEDGE_MEMORY;
use uuid::Uuid;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/memory", get(list).post(remember))
        .route("/v2/memory/clear", post(clear))
        .route("/v2/memory/{id}", get(detail).patch(revise).delete(forget))
}

fn granted(app: &App) -> Result<&Kernel, ApiError> {
    if !app.features().contains_feature_id(KNOWLEDGE_MEMORY) {
        return Err(ApiError::status(
            StatusCode::SERVICE_UNAVAILABLE,
            "knowledge/memory is not enabled",
        ));
    }
    Ok(app.kernel())
}

fn class(kind: wire::MemoryClass) -> MemoryClass {
    match kind {
        wire::MemoryClass::Personal => MemoryClass::Personal,
        wire::MemoryClass::Knowledge => MemoryClass::Knowledge,
    }
}

fn item(m: memory::Memory) -> wire::Memory {
    let class = match m.class {
        MemoryClass::Personal => wire::MemoryClass::Personal,
        MemoryClass::Knowledge => wire::MemoryClass::Knowledge,
    };
    let origin = match m.origin {
        memory::Origin::Owner => wire::Origin::Owner,
        memory::Origin::Distilled => wire::Origin::Distilled,
    };
    wire::Memory {
        id: m.id,
        class,
        origin,
        text: m.text,
        revision: m.revision,
        forgotten: m.forgotten,
        revised_at_ms: m.revised_at_ms,
        sources: m
            .sources
            .into_iter()
            .map(|s| wire::Source {
                session: s.session.0,
                seq: s.seq,
            })
            .collect(),
    }
}

async fn list(
    State(app): State<App>,
    Query(query): Query<wire::MemoryQuery>,
) -> Reply<wire::MemoryPage> {
    let kernel = granted(&app)?;
    let after = query
        .after
        .map(|token| {
            let raw = URL_SAFE_NO_PAD.decode(token).map_err(invalid)?;
            serde_json::from_slice(&raw).map_err(invalid)
        })
        .transpose()?;
    let page = kernel
        .memories(query.class.map(class), after, query.limit.unwrap_or(50))
        .await?;
    let next = page
        .next
        .map(|cursor| serde_json::to_vec(&cursor).map(|v| URL_SAFE_NO_PAD.encode(v)))
        .transpose()
        .map_err(super::encoding)?;
    Ok(Json(wire::MemoryPage {
        distillation: app.distillation_state(),
        memories: page.memories.into_iter().map(item).collect(),
        next,
    }))
}

async fn detail(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<wire::MemoryDetail> {
    let (memory, sources) = granted(&app)?.memory_detail(id).await?;
    let evidence = sources
        .into_iter()
        .map(|s| match s {
            memory::SourceContent::Available(row) => wire::Evidence::Available(view::entry(row)),
            memory::SourceContent::Expired { at_ms } => wire::Evidence::Expired(at_ms),
        })
        .collect();
    Ok(Json(wire::MemoryDetail {
        memory: item(memory),
        evidence,
    }))
}

async fn remember(State(app): State<App>, Json(body): Json<wire::Remember>) -> Reply<wire::Memory> {
    let memory = granted(&app)?
        .remember(body.operation, class(body.class), body.text)
        .await?;
    Ok(Json(item(memory)))
}

async fn revise(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Revise>,
) -> Reply<wire::Memory> {
    let memory = granted(&app)?
        .revise(body.operation, id, Some(body.expected_revision), body.text)
        .await?;
    Ok(Json(item(memory)))
}

async fn forget(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(body): Query<wire::Forget>,
) -> Reply<wire::Memory> {
    let memory = granted(&app)?
        .forget(body.operation, id, Some(body.expected_revision))
        .await?;
    Ok(Json(item(memory)))
}

async fn clear(State(app): State<App>) -> Reply<usize> {
    Ok(Json(granted(&app)?.clear_memory().await?))
}
