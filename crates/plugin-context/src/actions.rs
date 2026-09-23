//! Trusted business-action binding. Ontology definitions do not register tools.
use super::*;
use miumiu_contracts::llm::AgentEvent;
use miumiu_contracts::tools::{MemoryExposureContract, ToolOutcome as RuntimeOutcome};
use miumiu_core::{FeatureInstanceId, FeatureScopeId, FeatureSnapshot};
use plugin_tools::{
    types::{Tool, ToolHandler, ToolInvocationContext},
    DerivedToolOutput, ToolRegistration, ToolRegistry, ToolSetSnapshot,
};
use std::collections::BTreeMap;
use std::sync::Weak;

const NS_BINDINGS: &str = "context.action_bindings";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionArgument {
    Input { name: String },
    TargetProperty { name: String },
    Literal { value: Value },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionBinding {
    pub action: RecordPin,
    pub tool_name: String,
    pub arguments: BTreeMap<String, ActionArgument>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredBinding {
    binding: ActionBinding,
    tool_hash: String,
    feature_instance: FeatureInstanceId,
}

pub struct ActionRegistrations {
    registry: Weak<ToolRegistry>,
    scope: FeatureScopeId,
    tools: std::collections::HashMap<String, (FeatureInstanceId, ToolRegistration)>,
}

const NS_ACTION_COMPLETIONS: &str = "context.action_completions";

#[derive(Clone, Serialize, Deserialize)]
struct ActionCompletionIntent {
    era: mmdb::native_memory::EraId,
    run: RunContext,
    prepared: RecordPin,
    call_id: String,
    operation: OperationId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeAction {
    target: RecordPin,
    inputs: Properties,
}

struct BoundAction {
    coordinator: Arc<ContextCoordinator>,
    binding: StoredBinding,
    optional_inputs: std::collections::BTreeSet<String>,
    /// Serialize duplicate delivery, including before the mmdb prepare receipt.
    dispatch: Mutex<()>,
}

impl ContextCoordinator {
    async fn finish_action_original(
        &self,
        intent: ActionCompletionIntent,
        recovering: bool,
    ) -> anyhow::Result<Option<(WriteReceipt, ActionStatus)>> {
        anyhow::ensure!(
            intent.era == self.database.era_id(),
            "action completion belongs to a retired context era"
        );
        let access = self.access(Some(&intent.run), Actor::System);
        let operation = intent.operation;
        if let Some(receipt) = self
            .call(access.clone(), move |store| {
                store.operation_receipt(operation)
            })
            .await?
        {
            self.state.apply(
                NS_ACTION_COMPLETIONS,
                vec![StateMutation::Delete {
                    key: operation.to_string().into_bytes(),
                    expected_revision: None,
                }],
            )?;
            let pin = receipt.pin.clone();
            let record = self.call(access, move |store| store.read(&pin)).await?;
            let RecordBody::ActionExecution(execution) = record.body else {
                anyhow::bail!("invalid action completion receipt");
            };
            return Ok(Some((receipt, execution.status)));
        }
        let session = intent.run.thread_id.clone();
        let call_id = intent.call_id.clone();
        let (call, result) = self
            .call(access.clone(), move |store| {
                store.tool_history(&session, &call_id)
            })
            .await?;
        if result.is_none() && !recovering {
            return Ok(None);
        }
        let outcome = result
            .as_ref()
            .and_then(|header| match &header.history {
                Some(HistoryEntry {
                    kind: HistoryKind::ToolResult { outcome, .. },
                    ..
                }) => Some(*outcome),
                _ => None,
            })
            .unwrap_or(if call.is_some() {
                ToolOutcome::EffectUnknown
            } else {
                ToolOutcome::RejectedBeforeDispatch
            });
        let status = match outcome {
            ToolOutcome::Succeeded => ActionStatus::Succeeded,
            ToolOutcome::EffectUnknown => ActionStatus::EffectUnknown,
            ToolOutcome::FailedNoEffect => ActionStatus::FailedNoEffect,
            ToolOutcome::RejectedBeforeDispatch => ActionStatus::RejectedBeforeDispatch,
        };
        let mut original = None;
        let source = if let Some(header) = result {
            match self.read_payload(header.pin.clone(), 0, 1).await {
                Ok(_) => {
                    if header.payload.bytes <= 512 * 1024 {
                        original = Some(self.read_json(&header).await?);
                    }
                    Some(header.pin)
                }
                Err(error) if super::rejected_intent(&error) => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let source = match source {
            Some(pin) => pin,
            None => {
                self.append(
                    &intent.run,
                    format!("{}:recovery-outcome", intent.call_id),
                    HistoryKind::Notice,
                    serde_json::json!({"action_outcome":outcome,"original_unavailable":true}),
                )
                .await?
                .pin
            }
        };
        let event = original.and_then(|value| serde_json::from_value::<AgentEvent>(value).ok());
        let summary = match event {
            Some(AgentEvent::ToolEnd { result, error, .. }) => {
                serde_json::json!({"source":source,"output":bounded_tool_output(&result,8192),"error":error})
            }
            _ => {
                serde_json::json!({"source":source,"output":"Read the recorded source for the original outcome.","error":null})
            }
        };
        let receipt = self
            .call(access, move |store| {
                store.finish_action(operation, intent.prepared, status, summary, vec![source])
            })
            .await?;
        self.state.apply(
            NS_ACTION_COMPLETIONS,
            vec![StateMutation::Delete {
                key: operation.to_string().into_bytes(),
                expected_revision: None,
            }],
        )?;
        Ok(Some((receipt, status)))
    }

    pub async fn recover_action_completions(&self) -> anyhow::Result<usize> {
        let mut count = 0;
        loop {
            let batch = self.state.scan_prefix(NS_ACTION_COMPLETIONS, [], 64)?;
            if batch.is_empty() {
                return Ok(count);
            }
            for entry in batch {
                let intent: ActionCompletionIntent = serde_json::from_value(entry.value)?;
                match self.finish_action_original(intent, true).await {
                    Ok(_) => count += 1,
                    Err(error) if super::rejected_intent(&error) => {
                        // The execution identity already exists. Unavailable
                        // provenance cannot authorize a new external dispatch.
                        self.state.apply(
                            NS_ACTION_COMPLETIONS,
                            vec![StateMutation::Delete {
                                key: entry.key,
                                expected_revision: Some(entry.revision),
                            }],
                        )?;
                        tracing::warn!("action completion source is unavailable; execution remains subject to reconciliation");
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    /// Called by trusted harness setup, never exposed as a model command.
    /// Registers an explicit tool with the bound tool's permissions and effect.
    pub async fn bind_action(
        self: &Arc<Self>,
        registry: &Arc<ToolRegistry>,
        scope: FeatureScopeId,
        features: &FeatureSnapshot,
        binding: ActionBinding,
    ) -> anyhow::Result<String> {
        let _guard = self.write.lock().await;
        anyhow::ensure!(
            !binding.tool_name.starts_with("action_") && binding.tool_name != "context",
            "recursive context action bindings are forbidden"
        );
        anyhow::ensure!(
            binding.arguments.len() <= 128 && serde_json::to_vec(&binding)?.len() <= 64 * 1024,
            "action binding exceeds its bound"
        );
        let snapshot = registry.snapshot(scope, features);
        let tool = snapshot
            .get(&binding.tool_name)
            .ok_or_else(|| anyhow::anyhow!("binding references an unavailable tool"))?;
        let tool_hash = binding_tool_hash(&tool)?;
        let feature_instance = snapshot
            .feature_instance(&binding.tool_name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("bound feature instance is unavailable"))?;
        let stored = StoredBinding {
            binding,
            tool_hash,
            feature_instance,
        };
        let bound = self.bound_action_tool(&snapshot, stored.clone()).await?;
        let name = bound.name.clone();
        let bindings = self.state.scan_prefix(NS_BINDINGS, [], 257)?;
        anyhow::ensure!(
            bindings.len() < 256 || self.state.get(NS_BINDINGS, &name)?.is_some(),
            "too many action bindings"
        );
        let previous = self.state.get(NS_BINDINGS, &name)?;
        let stored_value = serde_json::to_value(&stored)?;
        self.state.put(NS_BINDINGS, &name, stored_value)?;
        if let Err(error) =
            self.register_action_tool(registry, scope, stored.feature_instance, bound)
        {
            match previous {
                Some(previous) => {
                    self.state.put(NS_BINDINGS, &name, previous.value)?;
                }
                None => {
                    self.state.apply(
                        NS_BINDINGS,
                        vec![StateMutation::Delete {
                            key: name.as_bytes().to_vec(),
                            expected_revision: None,
                        }],
                    )?;
                }
            }
            return Err(error);
        }
        Ok(name)
    }

    fn register_action_tool(
        &self,
        registry: &Arc<ToolRegistry>,
        scope: FeatureScopeId,
        instance: FeatureInstanceId,
        tool: Tool,
    ) -> anyhow::Result<()> {
        let mut scopes = self
            .action_registrations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        scopes.retain(|owned| owned.registry.strong_count() > 0);
        let weak = Arc::downgrade(registry);
        let index = match scopes
            .iter()
            .position(|owned| owned.scope == scope && Weak::ptr_eq(&owned.registry, &weak))
        {
            Some(index) => index,
            None => {
                scopes.push(ActionRegistrations {
                    registry: weak,
                    scope,
                    tools: Default::default(),
                });
                scopes.len() - 1
            }
        };
        let owned = &mut scopes[index].tools;
        if let Some((previous_instance, registration)) = owned.get_mut(&tool.name) {
            anyhow::ensure!(
                *previous_instance == instance,
                "an existing action binding cannot change its feature instance"
            );
            registration.replace(tool)?;
        } else {
            let name = tool.name.clone();
            let registration =
                registry.register_scoped_for_instance(scope, instance.clone(), tool)?;
            owned.insert(name, (instance, registration));
        }
        Ok(())
    }

    pub async fn restore_action_bindings(
        self: &Arc<Self>,
        registry: &Arc<ToolRegistry>,
        scope: FeatureScopeId,
        features: &FeatureSnapshot,
    ) -> anyhow::Result<usize> {
        let _guard = self.write.lock().await;
        let bindings = self.state.scan_prefix(NS_BINDINGS, [], 257)?;
        anyhow::ensure!(bindings.len() <= 256, "too many action bindings");
        let mut restored = 0;
        let snapshot = registry.snapshot(scope, features);
        for binding in bindings {
            let stored: StoredBinding = serde_json::from_value(binding.value)?;
            let instance = stored.feature_instance.clone();
            match self.bound_action_tool(&snapshot, stored).await {
                Ok(tool) => {
                    self.register_action_tool(registry, scope, instance, tool)?;
                    restored += 1;
                }
                Err(error) => tracing::warn!(
                    "action binding unavailable until its pinned contract is restored: {error}"
                ),
            }
        }
        Ok(restored)
    }

    pub async fn action_availability(
        &self,
    ) -> anyhow::Result<(
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
        u64,
    )> {
        let bindings = self.state.scan_prefix(NS_BINDINGS, [], 257)?;
        anyhow::ensure!(bindings.len() <= 256, "too many action bindings");
        let bindings = bindings
            .into_iter()
            .map(|entry| serde_json::from_value::<StoredBinding>(entry.value))
            .collect::<Result<Vec<_>, _>>()?;
        for _ in 0..3 {
            let epoch = self.availability_epoch().await?;
            let pins = bindings
                .iter()
                .map(|binding| binding.binding.action.clone())
                .collect::<Vec<_>>();
            let (all, available) = self
                .call(self.access(None, Actor::System), move |store| {
                    let mut all = std::collections::HashSet::new();
                    let mut available = std::collections::HashSet::new();
                    for pin in pins {
                        let name = format!("action_{}", pin.record.id);
                        all.insert(name.clone());
                        match store
                            .validate_current(&[pin], Some(chrono::Utc::now().timestamp_millis()))
                        {
                            Ok(()) => {
                                available.insert(name);
                            }
                            Err(
                                ContextError::Unavailable(_)
                                | ContextError::AccessDenied
                                | ContextError::NotFound(_)
                                | ContextError::RevisionConflict { .. },
                            ) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Ok((all, available))
                })
                .await?;
            if self.availability_epoch().await? == epoch {
                return Ok((all, available, epoch));
            }
        }
        anyhow::bail!("context changed while reading action descriptors")
    }

    pub async fn model_tools(
        &self,
        registry: &Arc<ToolRegistry>,
        scope: FeatureScopeId,
        features: &FeatureSnapshot,
    ) -> anyhow::Result<(ToolSetSnapshot, u64)> {
        let (all, available, epoch) = self.action_availability().await?;
        let weak = Arc::downgrade(registry);
        {
            let mut scopes = self
                .action_registrations
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for owned in scopes
                .iter_mut()
                .filter(|owned| Weak::ptr_eq(&owned.registry, &weak))
            {
                owned
                    .tools
                    .retain(|name, _| !all.contains(name) || available.contains(name));
            }
        }
        Ok((registry.snapshot(scope, features), epoch))
    }

    async fn bound_action_tool(
        self: &Arc<Self>,
        snapshot: &ToolSetSnapshot,
        binding: StoredBinding,
    ) -> anyhow::Result<Tool> {
        let tool = snapshot
            .get(&binding.binding.tool_name)
            .ok_or_else(|| anyhow::anyhow!("bound tool is unavailable"))?;
        anyhow::ensure!(
            snapshot.feature_instance(&binding.binding.tool_name)
                == Some(&binding.feature_instance),
            "bound feature instance changed"
        );
        anyhow::ensure!(
            binding_tool_hash(&tool)? == binding.tool_hash,
            "bound tool contract changed"
        );
        let pin = binding.binding.action.clone();
        let definition = self
            .call(self.access(None, Actor::System), move |store| {
                store.validate_current(
                    std::slice::from_ref(&pin),
                    Some(chrono::Utc::now().timestamp_millis()),
                )?;
                let record = store.read(&pin)?;
                if store.head(&pin.record)?.pin != pin {
                    return Err(ContextError::InvalidInput(
                        "bound action version changed".into(),
                    ));
                }
                match record.body {
                    RecordBody::Action(definition) => Ok(definition),
                    _ => Err(ContextError::InvalidInput(
                        "binding needs an action definition".into(),
                    )),
                }
            })
            .await?;
        let input_schema = action_inputs_schema(&definition.inputs);
        let optional_inputs = definition
            .inputs
            .iter()
            .filter(|(_, property)| !property.required)
            .map(|(name, _)| name.clone())
            .collect();
        Ok(Tool {
            name: format!("action_{}", binding.binding.action.record.id),
            description: format!("Business action {}: {}. Target must be an exact current object RecordPin. Inputs follow the action contract. Execution checks target and action versions and preconditions, and records the actual result. Bound tool: {}.", definition.name, definition.description, binding.binding.tool_name),
            input_schema: serde_json::json!({"type":"object","required":["target","inputs"],"additionalProperties":false,"properties":{
                "target":super::tool::schema::record_pin_schema(),"inputs":input_schema}}),
            output_schema: serde_json::json!({}),
            feature: tool.feature,
            effect: tool.effect,
            memory_exposure: MemoryExposureContract::none(),
            handler: Arc::new(BoundAction { coordinator: self.clone(), binding, optional_inputs, dispatch: Mutex::new(()) }),
        })
    }
}

#[async_trait::async_trait]
impl ToolHandler for BoundAction {
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        let value = self.execute(input, invocation).await?;
        let pin: RecordPin =
            serde_json::from_value(value.get("pin").cloned().ok_or_else(|| {
                anyhow::anyhow!("business action result lacks its execution source")
            })?)?;
        Ok(DerivedToolOutput {
            value,
            sources: vec![pin],
        })
    }

    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let _guard = self.dispatch.lock().await;
        let mut request: InvokeAction = serde_json::from_value(input.clone())?;
        // Strict providers spell omitted optional properties as null. Native
        // ontology values retain the original absent-property semantics.
        request
            .inputs
            .retain(|name, value| !value.is_null() || !self.optional_inputs.contains(name));
        let run = invocation
            .run
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("business actions require a harness run"))?;
        let identity = invocation
            .idempotency_key()
            .ok_or_else(|| anyhow::anyhow!("business actions require a stable invocation"))?;
        let snapshot = invocation
            .tool_snapshot()
            .ok_or_else(|| anyhow::anyhow!("business actions require a validated tool snapshot"))?;
        let tool = snapshot
            .get(&self.binding.binding.tool_name)
            .ok_or_else(|| anyhow::anyhow!("bound tool is unavailable in this feature scope"))?;
        anyhow::ensure!(
            snapshot.feature_instance(&tool.name) == Some(&self.binding.feature_instance),
            "bound feature instance changed"
        );
        anyhow::ensure!(
            binding_tool_hash(&tool)? == self.binding.tool_hash,
            "bound tool contract changed"
        );
        let identity = format!("{}:action:{identity}", run.run_id);
        let prepare = operation_id(&format!("{identity}:prepare"));
        let action = self.binding.binding.action.clone();
        let action_invocation = ActionInvocation {
            action,
            target: request.target,
            inputs: request.inputs,
            sources: Vec::new(),
        };
        let coordinator = &self.coordinator;
        let access = coordinator.access(Some(run), Actor::System);
        let replay = coordinator
            .call(access.clone(), move |store| {
                store.operation_receipt(prepare)
            })
            .await?;
        if let Some(receipt) = replay {
            // Replay must also verify the same request; operation receipts alone
            // must not turn a changed target into a successful previous action.
            let expected = action_invocation.clone();
            coordinator
                .call(access.clone(), move |store| {
                    store.prepare_action(prepare, expected)?;
                    Ok(())
                })
                .await?;
            let operation = operation_id(&format!("{identity}:finish"));
            if let Some(entry) = coordinator
                .state
                .get(NS_ACTION_COMPLETIONS, operation.to_string())?
            {
                coordinator
                    .finish_action_original(serde_json::from_value(entry.value)?, false)
                    .await?;
            }
            let head = coordinator
                .call(access, move |store| {
                    store.read(&store.head(&receipt.pin.record)?.pin)
                })
                .await?;
            return replay_action(head);
        }
        let target = action_invocation.target.clone();
        let target = coordinator
            .call(access.clone(), move |store| store.read(&target))
            .await?;
        let RecordBody::Object(target_properties) = target.body else {
            anyhow::bail!("action target must be an object");
        };
        let mut arguments = serde_json::Map::new();
        for (name, argument) in &self.binding.binding.arguments {
            let value = match argument {
                ActionArgument::Input { name } => action_invocation
                    .inputs
                    .get(name)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing bound action input: {name}"))?,
                ActionArgument::TargetProperty { name } => target_properties
                    .get(name)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing target property: {name}"))?,
                ActionArgument::Literal { value } => value.clone(),
            };
            arguments.insert(name.clone(), value);
        }
        let arguments = Value::Object(arguments);
        let validator = jsonschema::Validator::new(&tool.input_schema)?;
        anyhow::ensure!(
            validator.is_valid(&arguments),
            "bound action arguments do not satisfy the tool schema"
        );
        let prepared = coordinator
            .call(access.clone(), move |store| {
                store.prepare_action_once(prepare, action_invocation)
            })
            .await?;
        if prepared.already_present {
            let record = prepared.receipt.pin.record;
            let current = coordinator
                .call(access, move |store| store.read(&store.head(&record)?.pin))
                .await?;
            return replay_action(current);
        }
        let prepared = prepared.receipt;
        let call_id = format!("{identity}:bound");
        let completion = ActionCompletionIntent {
            era: coordinator.database.era_id(),
            run: run.clone(),
            prepared: prepared.pin,
            call_id: call_id.clone(),
            operation: operation_id(&format!("{identity}:finish")),
        };
        coordinator.state.put(
            NS_ACTION_COMPLETIONS,
            completion.operation.to_string(),
            serde_json::to_value(&completion)?,
        )?;
        let start = AgentEvent::ToolStart {
            tool_call_id: call_id.clone(),
            tool_name: tool.name.clone(),
            arguments: arguments.clone(),
            effect_contract: tool.effect,
            memory_exposure: tool.memory_exposure.clone(),
        };
        coordinator
            .append(
                run,
                format!("{call_id}:call"),
                HistoryKind::ToolCall {
                    message_id: None,
                    call_id: call_id.clone(),
                    tool_name: tool.name.clone(),
                },
                serde_json::to_value(start)?,
            )
            .await?;
        let bound_context = invocation.clone().with_invocation_id(call_id.clone());
        let result = snapshot
            .execute(&tool.name, &arguments, &bound_context)
            .await?;
        let outcome = match result.outcome {
            RuntimeOutcome::Succeeded => ToolOutcome::Succeeded,
            RuntimeOutcome::RejectedBeforeDispatch => ToolOutcome::RejectedBeforeDispatch,
            RuntimeOutcome::FailedNoEffect => ToolOutcome::FailedNoEffect,
            RuntimeOutcome::EffectUnknown => ToolOutcome::EffectUnknown,
        };
        let raw = result.output.to_string();
        let end = AgentEvent::ToolEnd {
            tool_call_id: call_id.clone(),
            tool_name: tool.name,
            result: raw.clone(),
            success: result.success,
            outcome: result.outcome,
            error: result.error.clone(),
        };
        coordinator
            .append_with_sources(
                run,
                format!("{call_id}:result"),
                HistoryKind::ToolResult { call_id, outcome },
                serde_json::to_value(end)?,
                result.context_sources,
            )
            .await?;
        if coordinator
            .fail_action_completion
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected stop after durable action result");
        }
        let (receipt, status) = coordinator
            .finish_action_original(completion, false)
            .await?
            .ok_or_else(|| anyhow::anyhow!("action original is not committed"))?;
        if !result.success {
            anyhow::bail!(
                "business action finished as {status:?}; execution record {} revision {}",
                receipt.pin.record.id,
                receipt.pin.revision
            );
        }
        Ok(serde_json::to_value(receipt)?)
    }
}

fn replay_action(record: ContextRecord) -> anyhow::Result<Value> {
    let RecordBody::ActionExecution(execution) = record.body else {
        anyhow::bail!("invalid action receipt");
    };
    match execution.status {
        ActionStatus::Succeeded => {
            Ok(serde_json::json!({"pin":record.header.pin,"result":execution.result}))
        }
        ActionStatus::Prepared | ActionStatus::EffectUnknown => anyhow::bail!(
            "previous action outcome is unresolved; reconcile it before another execution"
        ),
        status => {
            anyhow::bail!("previous action ended as {status:?}; automatic replay is disabled")
        }
    }
}

fn action_inputs_schema(properties: &BTreeMap<String, PropertyDefinition>) -> Value {
    let fields = properties
        .iter()
        .map(|(name, property)| {
            let schema = property_schema(&property.value_type);
            (
                name.clone(),
                if property.required {
                    schema
                } else {
                    serde_json::json!({"anyOf":[schema,{"type":"null"}]})
                },
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let required = properties
        .iter()
        .filter(|(_, property)| property.required)
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    serde_json::json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
}

fn property_schema(property: &PropertyType) -> Value {
    match property {
        PropertyType::Text => serde_json::json!({"type":"string"}),
        PropertyType::Boolean => serde_json::json!({"type":"boolean"}),
        PropertyType::Integer | PropertyType::Timestamp => serde_json::json!({"type":"integer"}),
        PropertyType::Number => serde_json::json!({"type":"number"}),
        PropertyType::Reference { .. } => super::tool::schema::record_pin_schema(),
        PropertyType::List { element } => {
            serde_json::json!({"type":"array","items":property_schema(element)})
        }
    }
}

fn binding_tool_hash(tool: &Tool) -> anyhow::Result<String> {
    let contract = tool_contract_schema_hash(&tool.input_schema, &tool.output_schema, tool.effect)?;
    Ok(blake3::hash(&serde_json::to_vec(
        &serde_json::json!({"contract":contract,"feature":tool.feature}),
    )?)
    .to_hex()
    .to_string())
}

/// Stable hash of a tool's input/output contract plus its effect class. Mirrors
/// the root runtime_executor helper exactly so action bindings pin unchanged
/// tool contracts.
fn tool_contract_schema_hash(
    input_schema: &serde_json::Value,
    output_schema: &serde_json::Value,
    effect: miumiu_contracts::tools::ToolEffectContract,
) -> anyhow::Result<String> {
    let encoded = serde_json::to_vec(&serde_json::json!({
        "input": input_schema,
        "output": output_schema,
        "effect": effect,
    }))?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}
