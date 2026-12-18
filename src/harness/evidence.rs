//! Read immutable report material through the same session and source grants.
use super::{
    ledger::{AttemptKey, AttemptLedger, AttemptPhase, AttemptRecord},
    AttemptCoordinator,
};
use crate::{
    runtime::{context::ContextCoordinator, conversation::ConversationDisposition, run::RunContext},
    tools::types::{DerivedToolOutput, Tool, ToolHandler, ToolInvocationContext},
};
use anyhow::{ensure, Context, Result};
use mmdb::{context::RecordPin, Actor};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Weak};

pub(crate) enum ArtifactReadError {
    SourceGone(&'static str),
    VisibilityConflict(&'static str),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for ArtifactReadError {
    fn from(err: anyhow::Error) -> Self {
        Self::Internal(err)
    }
}

impl From<ArtifactReadError> for anyhow::Error {
    fn from(err: ArtifactReadError) -> Self {
        match err {
            ArtifactReadError::SourceGone(msg) | ArtifactReadError::VisibilityConflict(msg) => {
                anyhow::anyhow!("{msg}")
            }
            ArtifactReadError::Internal(err) => err,
        }
    }
}

impl AttemptCoordinator {
    pub(crate) async fn with_verified_attempt_sources<T: Send + 'static>(
        &self,
        context: &ContextCoordinator,
        run: Option<&RunContext>,
        actor: Actor,
        attempt: &AttemptRecord,
        work_op: impl FnOnce(&AttemptLedger) -> Result<T> + Send + 'static,
    ) -> std::result::Result<(T, Vec<RecordPin>), ArtifactReadError> {
        let reader = context.session_reader(&attempt.session_id).await?;
        let Some(turn) = reader.find(&attempt.key.run_id).await? else {
            return Err(ArtifactReadError::SourceGone("artifact source no longer visible"));
        };
        if turn.disposition != ConversationDisposition::Visible {
            return Err(ArtifactReadError::SourceGone("artifact source no longer visible"));
        }
        let mut sources = attempt.scope.sources.clone();
        if let Some(used) = attempt.report.as_ref().and_then(|r| r.sources.as_ref()) {
            sources.extend(used.iter().cloned());
        }
        sources.extend(turn.items.first().and_then(|i| i.source.clone()));
        sources.sort();
        sources.dedup();
        let checked = sources.clone();
        let ledger = self.ledger().clone();
        let value = context
            .call(context.access(run, actor), move |store| {
                let _valid = store.validate_current_guard(&checked, None, None)?;
                Ok(work_op(&ledger))
            })
            .await
            .map_err(|_| ArtifactReadError::SourceGone("artifact sources are no longer current"))?
            .map_err(ArtifactReadError::Internal)?;
        if !reader.current().await? {
            return Err(ArtifactReadError::VisibilityConflict(
                "conversation visibility changed; refresh the run",
            ));
        }
        Ok((value, sources))
    }
}

struct ReadEvidence(Weak<AttemptCoordinator>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    run: Option<String>,
    attempt: Option<AttemptKey>,
    artifact: Option<String>,
    #[serde(default)]
    offset: usize,
}

impl ReadEvidence {
    async fn read(&self, input: &Value, ctx: &ToolInvocationContext) -> Result<DerivedToolOutput> {
        let req: Read = serde_json::from_value(input.clone())?;
        let host = self.0.upgrade().context("harness owner unavailable")?;
        let user = ctx.user_turn.as_ref().context("live user turn required")?;
        user.validate(ctx.feature_scope, ctx.run.as_ref()).await?;
        let owner = host.context.get().and_then(Weak::upgrade).context("history unavailable")?;
        let reader = owner.session_reader(user.session_id()).await?;
        let record = if let Some(key) = &req.attempt {
            ensure!(req.run.as_ref().is_none_or(|r| r == &key.run_id), "run and attempt differ");
            host.ledger().attempt(key)?
        } else if let Some(id) = &req.run {
            host.ledger().current(id)?
        } else {
            let mut found = None;
            for index in (reader.len().saturating_sub(32)..reader.len()).rev() {
                let turn = reader.turn(index).await?;
                if turn.disposition == ConversationDisposition::Visible && turn.run_id != user.run().run_id {
                    if let Some(record) = host.ledger().current(&turn.run_id)?.filter(|r| {
                        r.phase == AttemptPhase::Settled && r.artifacts.iter().any(|a| a.id.starts_with("git-"))
                    }) {
                        found = Some(record);
                        break;
                    }
                }
            }
            found
        }
        .context("no matching review in this session")?;
        ensure!(
            record.session_id == user.session_id() && record.work.is_none() && record.phase.is_terminal(),
            "report outside this session"
        );
        let attempt_ref = record.clone();
        let (data, sources) = host
            .with_verified_attempt_sources(&owner, Some(user.run()), Actor::Assistant, &attempt_ref, move |ledger| {
                if let Some(id) = req.artifact {
                    let pin = record.artifacts.iter().find(|a| a.id == id).context("artifact not found")?;
                    let raw = ledger.read_artifact(pin)?;
                    ensure!(raw.is_char_boundary(req.offset), "invalid byte offset");
                    let mut end = req.offset.saturating_add(32 * 1024).min(raw.len());
                    while !raw.is_char_boundary(end) {
                        end -= 1;
                    }
                    Ok(json!({ "reference": pin, "text": &raw[req.offset..end], "next_offset": (end < raw.len()).then_some(end) }))
                } else {
                    let mut material = Vec::new();
                    for pin in &record.artifacts {
                        if pin.id.starts_with("git-") {
                            let blob: Value = serde_json::from_str(&ledger.read_artifact(pin)?)?;
                            material.push(json!({ "reference": pin, "path": blob["path"], "commit": blob["commit"], "blob": blob["blob"], "offset": blob["offset"] }));
                        } else {
                            material.push(json!({ "reference": pin }));
                        }
                    }
                    Ok(json!({ "attempt": record.key, "artifacts": material }))
                }
            })
            .await
            .map_err(anyhow::Error::from)?;
        Ok(DerivedToolOutput { value: data, sources })
    }
}

#[async_trait::async_trait]
impl ToolHandler for ReadEvidence {
    fn requires_user_turn(&self) -> bool {
        true
    }
    async fn execute(&self, input: &Value, ctx: &ToolInvocationContext) -> Result<Value> {
        Ok(self.read(input, ctx).await?.value)
    }
    async fn execute_with_sources(&self, input: &Value, ctx: &ToolInvocationContext) -> Result<DerivedToolOutput> {
        self.read(input, ctx).await
    }
}

impl AttemptCoordinator {
    pub(crate) fn evidence_tool(self: &Arc<Self>) -> Tool {
        Tool {
            name: "review_evidence".into(),
            description: "Read the saved report and actual Git excerpts from a completed review in this conversation. Omit parameters to list the latest review; pass run and artifact for an exact immutable page.".into(),
            input_schema: json!({"type":"object","properties":{"run":{"type":"string"},"attempt":{"type":"object","required":["run_id","attempt_id","fence"],"properties":{"run_id":{"type":"string"},"attempt_id":{"type":"string"},"fence":{"type":"integer","minimum":1}}},"artifact":{"type":"string"},"offset":{"type":"integer","minimum":0}},"additionalProperties":false}),
            output_schema: json!({"type":"object"}),
            feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).expect("static feature"),
            effect: miumiu_contracts::tool::ToolEffectContract::read_only(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            distillable: false,
            handler: Arc::new(ReadEvidence(Arc::downgrade(self))),
        }
    }
}
