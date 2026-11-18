//! A child reservation is minted once per parent Run. The child dispatch and
//! each native model request compare-and-set the live parent attempt fence.
use super::super::delegate::{ChildBinding, GrantRevision};
use super::*;
use crate::agent::types::TokenUsage;
fn reservation(parent: &str) -> String {
    format!("child/{}", hash(parent))
}
impl AttemptLedger {
    pub(crate) fn child_parent_active(&self, key: &AttemptKey) -> Result<bool> {
        Ok(self
            .current(&key.run_id)?
            .is_some_and(|p| p.key == *key && p.phase == AttemptPhase::Running))
    }
    pub(crate) fn reserve_child(
        &self,
        binding: &ChildBinding,
        run_id: &str,
    ) -> Result<Option<String>> {
        let key = &binding.key;
        self.transaction(&key.run_id,None,|tx|{
            let parent=tx.current(key)?;
            ensure!(parent.phase==AttemptPhase::Running && serde_json::from_value::<GrantRevision>(parent.scope["delegate"].clone())?==binding.grant,"parent grant changed");
            let name=reservation(&key.run_id);
            if let Some(((prior,id),_))=get::<(ChildBinding,String)>(&self.state,&name)?{
                ensure!(prior.key==*key && prior.grant==binding.grant,"parent child allowance already spent");
                return Ok(Some(id));
            }
            tx.writes.push(put(name,&(binding,&run_id),0)?);
            tx.event(Some(key),"child_reserved",None,json!({"child_run_id":run_id,"budget":binding.budget,"profile":binding.grant.profile,"checkout":binding.grant.checkout}))?;
            Ok(None)
        })
    }
    pub(crate) fn owns_child(&self, parent: &str, child: &str) -> Result<bool> {
        Ok(
            get::<(ChildBinding, String)>(&self.state, &reservation(parent))?
                .is_some_and(|((_, id), _)| id == child),
        )
    }
    pub(crate) fn observed_model_usage(
        &self,
        a: &AttemptRecord,
    ) -> Result<Option<(usize, TokenUsage)>> {
        if a.scope["external_driver"] == true {
            let usage = a
                .report
                .as_ref()
                .and_then(|r| r.get("usage"))
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()?;
            return Ok(usage.map(|u| (0, u)));
        }
        let mut after = 0;
        let mut calls = 0usize;
        let mut responses = 0usize;
        let mut usage = TokenUsage::default();
        loop {
            let events = self.events(&a.key.run_id, after, 128)?;
            if events.is_empty() {
                break;
            }
            after = events.last().unwrap().cursor;
            for event in events {
                if event.key.as_ref() != Some(&a.key) {
                    continue;
                }
                match event.kind.as_str() {
                    "model_request_intent" => calls += 1,
                    "model_response" => {
                        if event.payload["actual_usage"].is_null() {
                            return Ok(None);
                        }
                        let observed: TokenUsage =
                            serde_json::from_value(event.payload["actual_usage"].clone())?;
                        usage.input_tokens =
                            usage.input_tokens.saturating_add(observed.input_tokens);
                        usage.output_tokens =
                            usage.output_tokens.saturating_add(observed.output_tokens);
                        usage.total_tokens =
                            usage.total_tokens.saturating_add(observed.total_tokens);
                        responses += 1;
                    }
                    _ => {}
                }
            }
        }
        Ok((calls == responses).then_some((calls, usage)))
    }
}
pub(super) fn guard(tx: &mut Transaction<'_>, scope: &Value) -> Result<Option<AttemptKey>> {
    let Some(value) = scope.get("parent").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let child: ChildBinding = serde_json::from_value(value.clone())?;
    let parent_key = child.key;
    ensure!(
        tx.run.parent_run_id.as_ref() == Some(&parent_key.run_id)
            && tx.ledger.owns_child(&parent_key.run_id, &tx.run.run_id)?,
        "child has no matching reservation"
    );
    let name = head_key(&parent_key.run_id);
    let (head, rev) = get::<RunSnapshot>(&tx.ledger.state, &name)?.context("parent Run missing")?;
    let parent = head.current.as_ref().context("parent attempt missing")?;
    ensure!(
        parent.key == parent_key
            && parent.phase == AttemptPhase::Running
            && parent.scope["delegate"] == serde_json::to_value(&child.grant)?
            && scope["workspace"] == parent.scope["workspace"]
            && scope["read_only"] == true
            && scope["checkout_revision"] == child.grant.checkout,
        "child authority expired"
    );
    tx.writes.push(put(name, &head, rev)?);
    Ok(Some(parent_key))
}
