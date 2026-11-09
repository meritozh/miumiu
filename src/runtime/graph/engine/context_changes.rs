use super::super::model::{GraphContextState, GraphNode, PlannerContext, ReplanCause};
use super::super::planner::{validate_generated_graph, PlannerPolicy};
use super::*;
use crate::runtime::run::RunContext;
use mmdb::context::{HistoryKind, RecordPin};
use mmdb::native_memory::Actor;

impl GraphEngine {
    pub(super) async fn planner_context(
        &self,
        run: &RunContext,
        state: &GraphContextState,
    ) -> anyhow::Result<PlannerContext> {
        let mut selected = PlannerContext {
            goal: state.goal.clone(),
            constraints: state.constraints.clone(),
            constraint_revision: state.constraint_revision,
            references: if self.work.is_some() {
                state.references.clone()
            } else {
                Vec::new()
            },
            records: Vec::new(),
        };
        if self.work.is_some() {
            return Ok(selected);
        }
        if !self
            .feature_snapshot
            .read()
            .await
            .contains_feature_id(crate::features::KNOWLEDGE_MEMORY)
        {
            return Ok(selected);
        }
        if let Some(context) = &self.context {
            let text = format!("{} {}", state.goal, state.constraints.join(" "));
            let recalled = context
                .recall(run, text.chars().take(4096).collect())
                .await?;
            let mut bytes = 0;
            for hit in recalled.hits.into_iter().take(12) {
                let size = serde_json::to_vec(&hit.record)?.len();
                if bytes + size <= 8192 {
                    bytes += size;
                    selected.records.push(hit.record);
                }
            }
        }
        Ok(selected)
    }

    /// Trusted harness entry point. Model-provided tool arguments never call
    /// this method. CAS prevents a stale UI from replacing a newer constraint.
    pub async fn update_constraints(
        &self,
        run_id: &str,
        expected_revision: u64,
        constraints: Vec<String>,
    ) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        anyhow::ensure!(
            constraints.len() <= 32 && constraints.iter().all(|value| !value.trim().is_empty()),
            "constraints must contain at most 32 non-empty entries"
        );
        anyhow::ensure!(
            serde_json::to_vec(&constraints)?.len() <= 16 * 1024,
            "constraints exceed 16 KiB"
        );
        let lock = self.run_lock(run_id).await;
        let _guard = lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        anyhow::ensure!(
            matches!(
                stored.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
            ),
            "constraints require an active run"
        );
        anyhow::ensure!(
            stored.value.context.constraint_revision == expected_revision,
            "constraint revision conflict"
        );
        anyhow::ensure!(
            self.failed_run_has_replan_budget(&stored.value)?,
            "no planner or replan budget for a constraint change"
        );
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("constraint revision overflow"))?;
        let mut run = stored.value;
        let source = if let Some(context) = &self.context {
            let access = context_run(&run);
            Some(
                context
                    .append(
                        &access,
                        format!("{run_id}:constraints:{revision}"),
                        HistoryKind::Notice,
                        json!({"user_constraints": constraints, "revision": revision}),
                    )
                    .await?
                    .pin,
            )
        } else {
            None
        };
        run.context.constraints = constraints;
        run.context.constraint_revision = revision;
        run.context.pending_change = Some(ReplanCause::UserConstraints { revision });
        run.context.constraint_sources = source.into_iter().collect();
        run.updated_at_ts = now_u64();
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::ConstraintsChanged,
                json!({"revision": revision}),
            )],
        )?;
        Ok(self
            .store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?
            .value)
    }

    pub(super) async fn consider_evidence(
        &self,
        run: &GraphRun,
        execution_id: &str,
    ) -> anyhow::Result<Option<GraphRun>> {
        if !self.failed_run_has_replan_budget(run)?
            || run.context.evidence_checked.as_deref() == Some(execution_id)
        {
            return Ok(None);
        }
        let sources = if let Some(context) = &self.context {
            let run_context = context_run(run);
            let execution = self
                .store
                .get_node_execution(&run.run_id, execution_id)?
                .ok_or_else(|| anyhow::anyhow!("evidence execution is missing"))?
                .value;
            let session = run.thread_id.clone();
            let call_id = execution_id.to_owned();
            let (_, original) = context
                .call(
                    context.access(Some(&run_context), Actor::System),
                    move |store| store.tool_history(&session, &call_id),
                )
                .await?;
            vec![
                context
                    .append_with_sources(
                        &run_context,
                        format!("{execution_id}:graph:evidence"),
                        HistoryKind::Notice,
                        json!({"execution": execution}),
                        original.into_iter().map(|header| header.pin).collect(),
                    )
                    .await?
                    .pin,
            ]
        } else {
            Vec::new()
        };
        let cause = run
            .context
            .pending_change
            .clone()
            .unwrap_or(ReplanCause::NewEvidence {
                execution_id: execution_id.to_owned(),
                sources,
            });
        self.replan_change(&run.run_id, cause).await
    }

    pub(super) async fn replan_change(
        &self,
        run_id: &str,
        cause: ReplanCause,
    ) -> anyhow::Result<Option<GraphRun>> {
        let Some(planner) = self.planner.clone() else {
            return Ok(None);
        };
        let lock = self.run_lock(run_id).await;
        let guard = lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if stored.value.running_node_id.is_some()
            || !matches!(
                stored.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Failed
            )
        {
            return Ok(None);
        }
        // Availability is a live context filter over the run's immutable tool
        // contracts. A replacement registry snapshot cannot redefine a replan.
        let tool_snapshot = self.capture_tool_snapshot().await?;
        if stored.value.tool_snapshot_digest != tool_snapshot.digest
            || stored.value.feature_digest != self.feature_snapshot.read().await.digest
        {
            return Ok(None);
        }
        let current = self.active_plan(&stored.value)?.value;
        if stored.value.replan_count >= current.graph.limits.max_replans {
            return Ok(None);
        }
        let cause = stored.value.context.pending_change.clone().unwrap_or(cause);
        if let ReplanCause::NewEvidence { execution_id, .. } = &cause {
            if stored.value.context.evidence_checked.as_ref() == Some(execution_id) {
                return Ok(None);
            }
        }
        let executions = self.store.list_node_executions(run_id)?;
        anyhow::ensure!(
            executions.iter().all(|execution| !matches!(
                execution.value.status,
                NodeExecutionStatus::Running
                    | NodeExecutionStatus::EffectUnknown
                    | NodeExecutionStatus::Suspended
            )),
            "cannot replan an unsettled execution"
        );
        let failed = match &cause {
            ReplanCause::ExecutionFailure {
                execution_id,
                node_id,
            } => {
                let failed = executions
                    .iter()
                    .find(|entry| &entry.value.execution_id == execution_id)
                    .ok_or_else(|| anyhow::anyhow!("failure execution is missing"))?
                    .value
                    .clone();
                anyhow::ensure!(
                    failed.node_id == *node_id && failed.status == NodeExecutionStatus::Failed,
                    "invalid failure trigger"
                );
                Some(failed)
            }
            _ => None,
        };
        let snapshot = stored.value.clone();
        let run_context = context_run(&snapshot);
        let mut in_flight = stored.value;
        in_flight.status = GraphRunStatus::Replanning;
        in_flight.completed_at_ts = None;
        let events = append_events(
            &mut in_flight,
            vec![EventSpec::run(
                RunEventKind::ReplanStarted,
                json!({"cause": cause, "fromRevision": current.revision}),
            )],
        )?;
        self.store
            .commit_run_events(CasWrite::update(in_flight, stored.revision), events)?;
        drop(guard);
        let cancellation = self.cancellation_token(run_id).await;
        let result = async {
            let selected = self
                .planner_context(&run_context, &snapshot.context)
                .await?;
            let mut references = selected
                .records
                .iter()
                .map(|record| record.header.pin.clone())
                .collect::<Vec<_>>();
            references.extend(selected.references.iter().cloned());
            if let ReplanCause::NewEvidence { sources, .. } = &cause {
                references.extend(sources.clone());
            }
            // Constraint source pins remain fixed even if recall selects newer objects.
            references.extend(snapshot.context.constraint_sources.clone());
            let observations = self.planner_observations(run_id, &cause)?;
            let request = ReplanRequest {
                run: Some(run_context.clone()),
                context: selected,
                cause: cause.clone(),
                completed_executions: executions.iter().map(|entry| entry.value.clone()).collect(),
                current_plan: current.clone(),
                failed_execution: failed,
                observations,
                available_tools: self.available_tools(&tool_snapshot).await?,
                source_inputs: snapshot.inputs.clone(),
                replan_count: snapshot.replan_count,
            };
            let proposed = if matches!(cause, ReplanCause::NewEvidence { .. }) {
                planner.consider_update(request).await?
            } else {
                Some(planner.replan(request).await?)
            };
            if let Some(proposed) = &proposed {
                validate_generated_graph(
                    &proposed.graph,
                    &self.available_tools(&tool_snapshot).await?,
                    &PlannerPolicy::default(),
                    Some(&current),
                )?;
                anyhow::ensure!(
                    !proposed.explanation.trim().is_empty(),
                    "replan requires an explanation"
                );
                self.validate_references(&run_context, references.clone())
                    .await?;
            }
            Ok::<_, anyhow::Error>((proposed, references))
        };
        let result = tokio::select! {
            _ = cancellation.cancelled() => return Ok(None),
            result = result => result,
        };
        let guard = lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("run disappeared during replanning"))?;
        if stored.value.status != GraphRunStatus::Replanning
            || stored.value.active_plan_revision != current.revision
            || cancellation.is_cancelled()
        {
            return Ok(None);
        }
        if stored.value.context.constraint_revision != snapshot.context.constraint_revision {
            // A user update while the model was running supersedes this reply.
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.updated_at_ts = now_u64();
            let events = append_events(
                &mut run,
                vec![EventSpec::run(
                    RunEventKind::ReplanDiscarded,
                    json!({"reason": "constraint revision changed"}),
                )],
            )?;
            return Ok(Some(
                self.store
                    .commit_run_events(CasWrite::update(run, stored.revision), events)?
                    .value,
            ));
        }
        let (proposed, references) = match result {
            Ok(result) => result,
            Err(error) => {
                drop(guard);
                self.restore_failed_replan(run_id, &error.to_string())
                    .await?;
                return Err(error);
            }
        };
        let _guard = guard;
        let mut run = stored.value;
        if let ReplanCause::NewEvidence { execution_id, .. } = &cause {
            run.context.evidence_checked = Some(execution_id.clone());
        }
        let Some(proposed) = proposed else {
            run.status = snapshot.status;
            run.completed_at_ts = snapshot.completed_at_ts;
            run.context.pending_evidence = None;
            let mut specs = vec![EventSpec::run(
                RunEventKind::EvidenceConsidered,
                json!({"cause": cause, "changed": false}),
            )];
            self.settle_replanned_frontier(&mut run, &current.graph, &mut specs)?;
            let events = append_events(&mut run, specs)?;
            return Ok(Some(
                self.store
                    .commit_run_events(CasWrite::update(run, stored.revision), events)?
                    .value,
            ));
        };
        // Sources may have changed between the model reply and the run lock.
        if let Err(error) = self
            .validate_references(&run_context, references.clone())
            .await
        {
            drop(_guard);
            self.restore_failed_replan(run_id, &error.to_string())
                .await?;
            return Err(error);
        }
        let revision = run
            .active_plan_revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("plan revision overflow"))?;
        let reason = match &cause {
            ReplanCause::ExecutionFailure { node_id, .. } => PlanRevisionReason::Replan {
                failed_node_id: node_id.clone(),
                explanation: proposed.explanation.clone(),
            },
            _ => PlanRevisionReason::ContextChange {
                cause: cause.clone(),
                explanation: proposed.explanation.clone(),
            },
        };
        let plan = PlanRevision {
            context_refs: references.clone(),
            constraint_revision: run.context.constraint_revision,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_owned(),
            revision,
            parent_revision: Some(run.active_plan_revision),
            reason,
            content_hash: stable_hash(&serde_json::to_value(&proposed.graph)?)?,
            graph: proposed.graph,
            created_at_ts: now_u64(),
        };
        validate_plan_revision(&plan)?;
        // Scheduler changes are staged; a validation error cannot erase the old frontier.
        let rebuilt = self.rebuild_after_replan(&mut run, &plan.graph, &executions);
        if let Err(error) = rebuilt {
            drop(_guard);
            self.restore_failed_replan(run_id, &error.to_string())
                .await?;
            return Err(error);
        }
        run.active_plan_revision = revision;
        run.status = GraphRunStatus::Running;
        run.running_node_id = None;
        run.replan_count += 1;
        run.context.references = references;
        run.context.pending_change = None;
        run.context.pending_evidence = None;
        run.suspension = None;
        run.error = None;
        run.completed_at_ts = None;
        run.updated_at_ts = now_u64();
        run.state_revision = run.state_revision.saturating_add(1);
        let mut specs = vec![
            EventSpec::run(
                RunEventKind::Replanned,
                json!({"fromRevision": current.revision, "toRevision": revision, "cause": cause, "explanation": proposed.explanation}),
            ),
            EventSpec::run(RunEventKind::PlanActivated, json!({"revision": revision})),
        ];
        self.settle_replanned_frontier(&mut run, &plan.graph, &mut specs)?;
        let events = append_events(&mut run, specs)?;
        Ok(Some(
            self.store
                .create_plan_and_activate(CasWrite::update(run, stored.revision), plan, events)?
                .value,
        ))
    }

    pub(super) async fn validate_references(
        &self,
        run: &RunContext,
        pins: Vec<RecordPin>,
    ) -> anyhow::Result<()> {
        if let Some(context) = &self.context {
            context
                .call(context.access(Some(run), Actor::System), move |store| {
                    store.validate_current(&pins, Some(chrono::Utc::now().timestamp_millis()))
                })
                .await?;
        }
        Ok(())
    }

    fn planner_observations(
        &self,
        run_id: &str,
        cause: &ReplanCause,
    ) -> anyhow::Result<Vec<PlannerObservation>> {
        let mut events = self.store.list_events(run_id, None, usize::MAX)?;
        events.reverse();
        events.truncate(16);
        events.reverse();
        let mut observations = Vec::new();
        let source_inputs = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("run missing"))?
            .value
            .inputs;
        for event in events {
            let kind = format!("{:?}", event.value.kind);
            let data = bounded_observation(event.value.payload, &source_inputs)?;
            observations.push(PlannerObservation {
                kind: kind.clone(),
                node_id: None,
                message: kind,
                data,
            });
        }
        if let ReplanCause::NewEvidence { execution_id, .. } = cause {
            if let Some(execution) = self.store.get_node_execution(run_id, execution_id)? {
                observations.push(PlannerObservation {
                    kind: "newEvidence".into(),
                    node_id: Some(execution.value.node_id),
                    message: "Assess whether this result changes the remaining work".into(),
                    data: bounded_observation(
                        execution.value.output.unwrap_or(Value::Null),
                        &source_inputs,
                    )?,
                });
            }
        }
        Ok(observations)
    }

    fn settle_replanned_frontier(
        &self,
        run: &mut GraphRun,
        graph: &GraphDefinition,
        specs: &mut Vec<EventSpec>,
    ) -> anyhow::Result<()> {
        if !run.ready_node_ids.is_empty() || run.context.pending_change.is_some() {
            return Ok(());
        }
        let executions = self.store.list_node_executions(&run.run_id)?;
        let completed = completed_node_ids(&executions, &run.state, run.active_plan_revision);
        if completed_terminal(graph, &completed) {
            run.completed_at_ts = Some(now_u64());
            match self.validate_template_completion(run, graph) {
                Ok(()) => {
                    run.status = GraphRunStatus::Completed;
                    specs.push(EventSpec::run(
                        RunEventKind::RunCompleted,
                        json!({"reason":"remaining work settled"}),
                    ));
                }
                Err(error) => {
                    run.status = GraphRunStatus::Failed;
                    run.error = Some(error.to_string());
                    specs.push(EventSpec::run(
                        RunEventKind::RunFailed,
                        json!({"reason":"templateContract", "error":run.error}),
                    ));
                }
            }
        }
        Ok(())
    }

    fn rebuild_after_replan(
        &self,
        run: &mut GraphRun,
        graph: &GraphDefinition,
        executions: &[Stored<NodeExecution>],
    ) -> anyhow::Result<()> {
        let succeeded = executions
            .iter()
            .map(|entry| &entry.value)
            .filter(|execution| execution.status == NodeExecutionStatus::Succeeded)
            .collect::<Vec<_>>();
        let mut retained = HashSet::new();
        let mut partial = HashSet::new();
        for execution in &succeeded {
            if let Some(node) = graph
                .nodes
                .iter()
                .find(|node| node.node_id == execution.node_id)
            {
                let original = self
                    .store
                    .get_plan(&run.run_id, execution.plan_revision)?
                    .ok_or_else(|| anyhow::anyhow!("execution plan is missing"))?;
                let original = original
                    .value
                    .graph
                    .nodes
                    .iter()
                    .find(|node| node.node_id == execution.node_id)
                    .ok_or_else(|| anyhow::anyhow!("execution node is missing"))?;
                anyhow::ensure!(
                    original == node,
                    "completed node '{}' cannot change definition",
                    node.node_id
                );
                if let Some(batch) = &execution.expansion {
                    let covered = succeeded
                        .iter()
                        .filter(|entry| entry.node_id == execution.node_id)
                        .filter_map(|entry| entry.expansion.as_ref())
                        .filter(|item| {
                            item.source_node_id == batch.source_node_id
                                && item.item_name == batch.item_name
                                && item.total == batch.total
                        })
                        .map(|item| item.index)
                        .collect::<HashSet<_>>();
                    if covered.len() != batch.total {
                        partial.insert(node.node_id.clone());
                    }
                }
                retained.insert(node.node_id.clone());
            }
        }
        retained.retain(|node| !partial.contains(node));
        clear_graph_scheduler_state(&mut run.state);
        let mut retained_order = retained.iter().cloned().collect::<Vec<_>>();
        retained_order.sort();
        ensure_object(&mut run.state)
            .insert("_graph".into(), json!({"retainedNodes": retained_order}));
        // Decisions come only from wholly completed nodes. Partial workers have
        // their outputs and execution ledger, but no successful outgoing edge.
        for node in graph
            .nodes
            .iter()
            .filter(|node| retained.contains(&node.node_id))
            .collect::<Vec<_>>()
        {
            let approval = succeeded
                .iter()
                .rev()
                .find(|entry| entry.node_id == node.node_id)
                .and_then(|entry| entry.output.as_ref())
                .and_then(|output| output.get("approved"))
                .and_then(Value::as_bool);
            let mut decisions = record_edge_decisions(
                graph,
                &node.node_id,
                &run.inputs,
                &mut run.state,
                EdgeOutcome::Success { approval },
            )?;
            if matches!(node.kind, NodeKind::Expand { .. }) {
                let mut remaining = graph.clone();
                remaining
                    .edges
                    .retain(|edge| !retained.contains(&edge.to_node_id));
                let output = run
                    .state
                    .get("nodes")
                    .and_then(|nodes| nodes.get(&node.node_id))
                    .cloned()
                    .unwrap_or(Value::Null);
                let vacuous = enqueue_expansion_targets(
                    &remaining,
                    node,
                    &output,
                    &run.inputs,
                    &mut decisions,
                    &mut run.state,
                )?;
                for node_id in vacuous {
                    retained.insert(node_id);
                }
            }
        }
        // Reconstruct from the original batch, then remove exactly the already
        // successful iterations. Failed/missing indices retain their identity.
        for (node_id, queue) in expansion_queues_mut(&mut run.state).iter_mut() {
            let queue = queue
                .as_array_mut()
                .ok_or_else(|| anyhow::anyhow!("invalid expansion queue"))?;
            let mut pending = Vec::new();
            for item in queue.drain(..) {
                let work: ExpansionExecution = serde_json::from_value(item.clone())?;
                if !succeeded.iter().any(|entry| {
                    entry.node_id == *node_id
                        && same_expansion(entry.expansion.as_ref(), Some(&work))
                }) {
                    pending.push(item);
                }
            }
            *queue = pending;
        }
        for node_id in &partial {
            anyhow::ensure!(
                has_expansion_work(&run.state, node_id),
                "partial expansion '{node_id}' lost its remaining source items"
            );
        }
        propagate_skips(graph, &mut run.state, &retained)?;
        run.ready_node_ids = compute_ready(graph, &run.state, &retained, &[]);
        if !retained.contains(&graph.entry_node_id) {
            run.ready_node_ids.insert(0, graph.entry_node_id.clone());
        }
        ensure_run_state_bound(&run.state)
    }

    pub(super) fn reject_duplicate_effect(
        &self,
        run: &GraphRun,
        node: &GraphNode,
        input: &Value,
        expansion: Option<&ExpansionExecution>,
    ) -> anyhow::Result<()> {
        if !node.effect_class.is_write() || run.active_plan_revision == 1 {
            return Ok(());
        }
        let identity = self.executor.effect_identity(node, input)?;
        for previous in self.store.list_node_executions(&run.run_id)? {
            let previous = previous.value;
            if previous.plan_revision == run.active_plan_revision
                || !previous.effect_class.is_write()
                || !matches!(
                    previous.status,
                    NodeExecutionStatus::Succeeded | NodeExecutionStatus::EffectUnknown
                )
            {
                continue;
            }
            let plan = self
                .store
                .get_plan(&run.run_id, previous.plan_revision)?
                .ok_or_else(|| anyhow::anyhow!("previous effect plan is missing"))?;
            let old = plan
                .value
                .graph
                .nodes
                .iter()
                .find(|old| old.node_id == previous.node_id)
                .ok_or_else(|| anyhow::anyhow!("previous effect node is missing"))?;
            let same_action = match (&node.kind, &old.kind) {
                (NodeKind::Tool { tool_name: a, .. }, NodeKind::Tool { tool_name: b, .. }) => {
                    a == b
                }
                _ => node.kind == old.kind,
            };
            let distinct_retained_iteration = match (expansion, previous.expansion.as_ref()) {
                (Some(current), Some(previous)) => {
                    old == node
                        && current.source_node_id == previous.source_node_id
                        && current.item_name == previous.item_name
                        && current.total == previous.total
                        && current.index != previous.index
                }
                _ => false,
            };
            let same_effect = !distinct_retained_iteration
                && same_action
                && self.executor.effect_identity(old, &previous.input)? == identity;
            anyhow::ensure!(
                !same_effect,
                "action duplicates settled execution '{}' from revision {}",
                previous.execution_id,
                previous.plan_revision
            );
        }
        Ok(())
    }
}

fn bounded_observation(value: Value, source_inputs: &Value) -> anyhow::Result<Value> {
    let value = super::super::planner::sanitized_observation(value, source_inputs);
    let encoded = serde_json::to_string(&value)?;
    if encoded.len() <= 2048 {
        Ok(value)
    } else {
        Ok(
            json!({"excerpt": encoded.chars().take(500).collect::<String>(), "contentHash": stable_hash(&value)?, "truncated": true}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_redacted_before_a_large_observation_becomes_an_excerpt() {
        for inputs in [json!({}), json!({"password":"review-secret"})] {
            let value = json!({"password":"review-secret","zz_padding":"x".repeat(3000)});
            let result = bounded_observation(value, &inputs).unwrap();
            let result = result.to_string();
            assert!(!result.contains("review-secret"));
            assert!(result.contains("REDACTED"));
        }
    }
}
