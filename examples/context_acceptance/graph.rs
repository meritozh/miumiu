//! Controlled task changes; every plan and replacement comes from the real LLM.
use anyhow::{ensure, Context, Result};
use miumiu::features::FeatureScopeId;
use miumiu::runtime::chat_runtime::Runtime;
use miumiu::runtime::graph::model::{
    GraphRun, GraphRunStatus, NodeExecutionStatus, PlannerContext, TemplateRef,
};
use miumiu::runtime::graph::{
    DraftCandidateRequest, GraphPlanner, GraphRunRequest, InitialPlanRequest, LlmGraphPlanner,
    PromotionRequest, TemplateManager, TemplateSelector, ToolContract,
};
use miumiu::runtime::run::RunContext;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

fn export(runtime: &Runtime, root: &Path, name: &str, run: &GraphRun) -> Result<()> {
    let store = runtime.graph_engine()?.store();
    super::save(
        root,
        &format!("{name}-graph.json"),
        &json!({
            "run":run,
            "plans":super::stored_values(store.list_plans(&run.run_id)?),
            "executions":super::stored_values(store.list_node_executions(&run.run_id)?),
            "effects":super::stored_values(store.list_effects(&run.run_id)?)
        }),
    )
}

fn tool_contracts(runtime: &Runtime) -> Result<Vec<ToolContract>> {
    runtime.tool_registry().snapshot(FeatureScopeId::GLOBAL, runtime.feature_snapshot()).list_tools().into_iter()
        .filter(|tool| matches!(tool.name.as_str(), "read" | "write"))
        .map(|tool| Ok(ToolContract {
            // Same documented contract fingerprint consumed by the executor;
            // keep the example outside the production planner's private helpers.
            schema_hash:Some(blake3::hash(&serde_json::to_vec(&json!({"input":tool.input_schema,"output":tool.output_schema,"effect":tool.effect}))?).to_hex().to_string()),
            name:tool.name,feature:tool.feature,description:tool.description,input_schema:tool.input_schema,output_schema:tool.output_schema,
            effect_class:tool.effect.effect_class,supports_idempotency:tool.effect.supports_idempotency_key,
        })).collect()
}

pub async fn exercise(runtime: &Runtime, root: &Path, scenario: &str) -> Result<()> {
    let session = format!("graph-{scenario}-{}", uuid::Uuid::new_v4());
    let run_id = uuid::Uuid::new_v4().to_string();
    let directory = root.join("workspace").join(&session);
    std::fs::create_dir(&directory)?;
    let evidence = directory.join(if scenario == "failure" {
        "not-delivered.txt"
    } else {
        "handoff.txt"
    });
    let fallback = directory.join("fallback.txt");
    let ordinary = "Controlled PMO acceptance project. SQLite cache rollout is pending owner review. No deployment, recovery or performance tests have been performed. This is a planning exercise, not a statement about a deployed system.";
    std::fs::write(&fallback, ordinary)?;
    if scenario != "failure" {
        std::fs::write(&evidence, ordinary)?;
    }
    let inputs = json!({
        "kickoffPath":directory.join("kickoff.txt"),
        "evidencePath":evidence,
        "fallbackPath":fallback,
        "reportPath":directory.join("release-plan.txt"),
        "blockerPath":directory.join("blocker.txt")
    });
    let goal = "Produce a local SQLite cache PMO release plan using the supplied paths. Initially use a simple linear four-node provisional plan: write kickoffPath with 'Planning started; checks pending'; read evidencePath; use a restricted reasoning node to produce {text:string} describing the evidence, dependencies, release decision and unexecuted checks; write that text to reportPath. Use input bindings for every file path. Do not open files while planning. The kickoff write must be the first node. Treat the incoming handoff as new task evidence, and reconsider the remaining plan if it introduces a concrete blocker. If evidencePath is unavailable, replace the failed read with fallbackPath and explicitly record the degraded evidence in the plan. If the user requires a separate blocker artifact, add a write to blockerPath before the final report. Preserve the completed kickoff and never repeat it. This exercise only creates local documents; it never deploys, trades or executes a database operation. Use limits maxNodes=12, maxFanout=4, maxSubgraphDepth=1, maxReplans=2. Do not introduce guessed tool names or parameter fields.".to_owned();
    let run_context = RunContext::external(&session, &run_id, runtime.feature_snapshot());
    let recalled = runtime
        .context()
        .recall(&run_context, "SQLite WAL PMO release".into())
        .await?;
    let context = PlannerContext {
        goal: goal.clone(),
        records: recalled
            .hits
            .into_iter()
            .take(12)
            .map(|hit| hit.record)
            .collect(),
        ..Default::default()
    };
    let tools = tool_contracts(runtime)?;
    eprintln!("{session}: initial real model plan");
    let planner =
        LlmGraphPlanner::new(runtime.router().clone()).with_context(runtime.context().clone());
    let graph = tokio::time::timeout(
        Duration::from_secs(300),
        planner.plan(InitialPlanRequest {
            run: Some(run_context),
            context: context.clone(),
            goal: goal.clone(),
            inputs: inputs.clone(),
            available_tools: tools,
        }),
    )
    .await
    .context("initial model planning exceeded 300 seconds")??;
    super::save(root, &format!("{session}-initial.json"), &graph)?;
    let mut request = GraphRunRequest::new(&session, graph, inputs);
    request.run_id = Some(run_id.clone());
    request.context.goal = goal;
    request.context.references = context
        .records
        .into_iter()
        .map(|record| record.header.pin)
        .collect();
    let mut run = runtime.graph_engine()?.create_run(request).await?;
    export(runtime, root, &session, &run)?;
    run = runtime.graph_engine()?.step(&run_id).await?;
    let completed = runtime
        .graph_engine()?
        .store()
        .list_node_executions(&run_id)?
        .into_iter()
        .filter(|row| row.value.status == NodeExecutionStatus::Succeeded)
        .collect::<Vec<_>>();
    ensure!(
        completed.len() == 1 && directory.join("kickoff.txt").is_file(),
        "initial plan did not perform exactly the required kickoff"
    );
    let kickoff_execution = completed[0].value.execution_id.clone();
    let kickoff_node = completed[0].value.node_id.clone();
    let kickoff = std::fs::read(directory.join("kickoff.txt"))?;
    if scenario == "constraints" {
        run=runtime.graph_engine()?.update_constraints(&run_id,run.context.constraint_revision,vec!["The release owner now requires a separate blockerPath artifact stating DEFER-RELEASE: restore drill is unexecuted. Add that local write before the final report; the final report must defer release pending an independently verified restore drill. Preserve the completed kickoff.".into()]).await?;
    } else if scenario == "evidence" {
        std::fs::write(&evidence,"New controlled PMO evidence: this acceptance project's planned SQLite dependency is 3.51.2. Public SQLite WAL documentation (https://www.sqlite.org/wal.html, snapshot 2026-09-09) reports a WAL-reset corruption defect fixed in 3.51.3; official backports include 3.44.6 and 3.50.7. The release owner requires a separate blockerPath artifact naming the incompatible version and upgrade gate before the final report. No release or restore drill has been executed. This supplied version is a scenario input, not a claim about this computer's installed SQLite.")?;
    }
    let outcome = async {
        for _ in 0..64 {
            eprintln!(
                "{session}: status {:?}, plan {}, replans {}",
                run.status, run.active_plan_revision, run.replan_count
            );
            export(runtime, root, &session, &run)?;
            if !matches!(
                run.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
            ) {
                break;
            }
            run = tokio::time::timeout(
                Duration::from_secs(300),
                runtime.graph_engine()?.step(&run_id),
            )
            .await
            .context("graph step exceeded 300 seconds")??;
        }
        export(runtime, root, &session, &run)?;
        ensure!(
            run.status == GraphRunStatus::Completed,
            "graph did not complete: {:?}: {:?}",
            run.status,
            run.error
        );
        ensure!(
            run.active_plan_revision > 1,
            "scenario did not trigger a changed plan"
        );
        let executions = runtime
            .graph_engine()?
            .store()
            .list_node_executions(&run_id)?;
        ensure!(
            executions
                .iter()
                .filter(|row| row.value.node_id == kickoff_node)
                .count()
                == 1,
            "kickoff was executed more than once"
        );
        ensure!(
            executions
                .iter()
                .any(|row| row.value.execution_id == kickoff_execution),
            "completed execution disappeared"
        );
        ensure!(
            std::fs::read(directory.join("kickoff.txt"))? == kickoff,
            "completed kickoff was altered"
        );
        ensure!(
            directory.join("release-plan.txt").is_file(),
            "no final PMO report"
        );
        if scenario != "failure" {
            ensure!(
                directory.join("blocker.txt").is_file(),
                "no required blocker artifact"
            );
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if outcome.is_err() {
        runtime.graph_engine()?.cancel(&run_id).await?;
    }
    super::snapshot(runtime, root, &session).await?;
    super::save(
        root,
        &format!("{session}-result.json"),
        &json!({"ok":outcome.is_ok(),"error":outcome.as_ref().err().map(ToString::to_string),"scenario":scenario,"runId":run_id,"session":session,"artifacts":directory}),
    )?;
    outcome
}

async fn finish(runtime: &Runtime, root: &Path, run: GraphRun) -> Result<GraphRun> {
    eprintln!("template run {}", run.thread_id);
    let outcome = tokio::time::timeout(
        Duration::from_secs(300),
        runtime.graph_engine()?.run_to_completion(&run.run_id),
    )
    .await;
    let result = match outcome {
        Ok(result) => result,
        Err(_) => {
            runtime.graph_engine()?.cancel(&run.run_id).await?;
            anyhow::bail!("template run exceeded 300 seconds")
        }
    }?;
    export(runtime, root, &result.thread_id, &result)?;
    ensure!(
        result.status == GraphRunStatus::Completed,
        "template run failed: {:?}",
        result.error
    );
    Ok(result)
}

pub async fn templates(runtime: &Runtime, root: &Path) -> Result<()> {
    let suite = format!("template-quality-{}", uuid::Uuid::new_v4());
    let directory = root.join("workspace").join(&suite);
    std::fs::create_dir(&directory)?;
    let inputs = |name: &str| json!({"outputPath":directory.join(format!("{name}.txt")),"blockerPath":directory.join(format!("{name}-blocker.txt")),"content":format!("PMO acceptance {name}: public SQLite cache release checks remain pending; no deployment or test execution is claimed.")});
    let schema = json!({"type":"object","additionalProperties":false,"required":["outputPath","blockerPath","content"],"properties":{"outputPath":{"type":"string"},"blockerPath":{"type":"string"},"content":{"type":"string"}}});
    let goal="Create one local PMO planning record: a single write node writes the exact content input to outputPath. Bind both values to their named workflow inputs. blockerPath is also a workflow input available for later owner changes, but the initial plan must not write it. Use maxNodes=12, maxFanout=4, maxSubgraphDepth=1, maxReplans=2. No deployment or database operations.".to_owned();
    let planner =
        LlmGraphPlanner::new(runtime.router().clone()).with_context(runtime.context().clone());
    let graph = tokio::time::timeout(
        Duration::from_secs(300),
        planner.plan(InitialPlanRequest {
            run: Some(RunContext::external(
                format!("{suite}-source"),
                format!("{suite}-planning"),
                runtime.feature_snapshot(),
            )),
            context: PlannerContext {
                goal: goal.clone(),
                ..Default::default()
            },
            goal: goal.clone(),
            inputs: inputs("source"),
            available_tools: tool_contracts(runtime)?,
        }),
    )
    .await
    .context("template initial plan exceeded 300 seconds")??;
    ensure!(
        graph.nodes.len() == 1,
        "template source was not the requested single-action plan"
    );
    let mut request = GraphRunRequest::new(format!("{suite}-source"), graph, inputs("source"));
    request.context.goal = goal.clone();
    let source = finish(
        runtime,
        root,
        runtime.graph_engine()?.create_run(request).await?,
    )
    .await?;
    let manager = TemplateManager::new(runtime.graph_engine()?.store().clone());
    let now = || chrono::Utc::now().timestamp_millis() as u64;
    let mut draft_request = DraftCandidateRequest::new(
        format!("{suite}-candidate-v1"),
        &source.run_id,
        "Reusable PMO planning record",
        now(),
    );
    draft_request.input_schema = schema.clone();
    let draft = manager.create_draft_from_successful_run(draft_request)?;
    let prepared =
        manager.prepare_candidate_test_run(&draft.value.candidate_id, &inputs("test-v1"))?;
    let mut request = GraphRunRequest::new(
        format!("{suite}-test-v1"),
        prepared.graph,
        inputs("test-v1"),
    );
    request.candidate_test = Some(prepared.provenance);
    let tested = finish(
        runtime,
        root,
        runtime.graph_engine()?.create_run(request).await?,
    )
    .await?;
    let validated = manager.validate_candidate(
        &draft.value.candidate_id,
        draft.revision,
        vec![tested.run_id],
        now(),
    )?;
    let first = manager
        .promote_candidate(PromotionRequest {
            candidate_id: draft.value.candidate_id,
            expected_candidate_revision: validated.revision,
            template_id: suite.clone(),
            name: "PMO record".into(),
            description: "Real tool-executed acceptance template".into(),
            now_ts: now(),
        })?
        .version
        .value;
    let reference = TemplateRef {
        template_id: suite.clone(),
        version: 1,
    };
    let mut a = GraphRunRequest::new(format!("{suite}-a"), first.graph.clone(), inputs("a"));
    a.template = Some(reference.clone());
    a.context.goal = goal.clone();
    let mut b = GraphRunRequest::new(format!("{suite}-b"), first.graph.clone(), inputs("b"));
    b.template = Some(reference.clone());
    b.context.goal = goal;
    let a = runtime.graph_engine()?.create_run(a).await?;
    let b = runtime.graph_engine()?.create_run(b).await?;
    runtime.graph_engine()?.update_constraints(&a.run_id,0,vec!["Before the existing final outputPath write, add a separate explicit write node to the workflow input blockerPath with content INDEPENDENT-RESTORE-REVIEW-REQUIRED. Preserve the original output write's input bindings and text. This only writes a local planning blocker; it does not perform a restore or grant approval.".into()]).await?;
    let improved = finish(runtime, root, a).await?;
    ensure!(
        improved.active_plan_revision > 1,
        "template A did not change its own plan"
    );
    let untouched = runtime
        .graph_engine()?
        .store()
        .get_run(&b.run_id)?
        .context("template B disappeared")?
        .value;
    ensure!(
        untouched.active_plan_revision == 1 && untouched.context.constraint_revision == 0,
        "template A changed template B"
    );
    ensure!(
        manager.resolve(&suite, TemplateSelector::Version(1))?.value == first,
        "immutable template version changed"
    );
    let b = finish(runtime, root, b).await?;
    ensure!(
        b.active_plan_revision == 1 && !directory.join("b-blocker.txt").exists(),
        "unmodified template B adopted A's blocker"
    );
    ensure!(
        std::fs::read_to_string(directory.join("a-blocker.txt"))?
            .contains("INDEPENDENT-RESTORE-REVIEW-REQUIRED"),
        "A blocker missing"
    );
    let mut request = DraftCandidateRequest::new(
        format!("{suite}-candidate-v2"),
        &improved.run_id,
        "PMO planning record with independent restore review gate",
        now(),
    );
    request.input_schema = schema;
    let draft = manager.create_draft_from_successful_run(request)?;
    ensure!(
        draft.value.origin_template == Some(reference.clone()),
        "improvement lost template origin"
    );
    let prepared =
        manager.prepare_candidate_test_run(&draft.value.candidate_id, &inputs("test-v2"))?;
    let mut request = GraphRunRequest::new(
        format!("{suite}-test-v2"),
        prepared.graph,
        inputs("test-v2"),
    );
    request.candidate_test = Some(prepared.provenance);
    let tested = finish(
        runtime,
        root,
        runtime.graph_engine()?.create_run(request).await?,
    )
    .await?;
    let validated = manager.validate_candidate(
        &draft.value.candidate_id,
        draft.revision,
        vec![tested.run_id],
        now(),
    )?;
    let second = manager
        .promote_candidate(PromotionRequest {
            candidate_id: draft.value.candidate_id,
            expected_candidate_revision: validated.revision,
            template_id: suite.clone(),
            name: "PMO record".into(),
            description: "Validated independent review gate".into(),
            now_ts: now(),
        })?
        .version
        .value;
    ensure!(
        second.version == 2 && second.origin_template == Some(reference),
        "new version lost lineage"
    );
    let resolved = manager.resolve(&suite, TemplateSelector::Version(2))?;
    let mut request = GraphRunRequest::new(
        format!("{suite}-selected-v2"),
        resolved.value.graph,
        inputs("selected-v2"),
    );
    request.template = Some(TemplateRef {
        template_id: suite.clone(),
        version: 2,
    });
    let selected = finish(
        runtime,
        root,
        runtime.graph_engine()?.create_run(request).await?,
    )
    .await?;
    ensure!(
        directory.join("selected-v2-blocker.txt").is_file(),
        "selected version 2 did not perform the improvement"
    );
    ensure!(
        manager.resolve(&suite, TemplateSelector::Version(1))?.value == first,
        "v1 changed during promotion"
    );
    super::save(
        root,
        &format!("{suite}-result.json"),
        &json!({"ok":true,"template":suite,"v1":first,"v2":second,"independentRuns":[improved.run_id,b.run_id],"selectedV2Run":selected.run_id,"artifacts":directory}),
    )?;
    Ok(())
}
