//! Explicit work CLI. Every mutation is one versioned request; observation and
//! export never acquire control authority or start a model turn.
use crate::{
    daemon::{
        client::DaemonClient,
        work_wire::{ArtifactResponse, ContentRequest},
    },
    memory::paths::RuntimePaths,
    work::*,
};
use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use miumiu_core::WorkId;
use mmdb::native_memory::OperationId;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{path::PathBuf, time::Duration};
use tokio::io::AsyncWriteExt;

#[derive(Clone, Copy, ValueEnum)]
pub enum CompletionArg {
    HumanReview,
    OnDelivery,
}
#[derive(Clone, Copy, ValueEnum)]
pub enum PurposeArg {
    Instruction,
    Material,
}

#[derive(Args)]
pub struct SpecArgs {
    /// Personal plan JSON: session, plan, max_rounds and optional schedule {first_at,interval_seconds,missed}.
    #[arg(long)]
    pub goal_plan_file: Option<PathBuf>,
    /// Pin this Work to one installed harness.
    #[arg(long)]
    pub harness: Option<String>,
    /// Limit execution to a read-only review of this explicitly granted directory.
    #[arg(long)]
    pub checkout: Option<PathBuf>,
    #[arg(long)]
    pub goal: String,
    #[arg(long = "requirement", required = true)]
    pub requirements: Vec<String>,
    #[arg(long = "directory")]
    pub directories: Vec<PathBuf>,
    #[arg(long = "web-origin")]
    pub web_origins: Vec<String>,
    #[arg(long, value_enum, default_value = "human-review")]
    pub completion: CompletionArg,
    #[arg(long)]
    pub max_model_calls: Option<u64>,
    #[arg(long)]
    pub max_tokens: Option<u64>,
    #[arg(long)]
    pub max_active_ms: Option<u64>,
}
impl SpecArgs {
    fn spec(self) -> anyhow::Result<ResearchSpec> {
        let directories = self
            .directories
            .into_iter()
            .map(std::fs::canonicalize)
            .collect::<Result<_, _>>()?;
        Ok(ResearchSpec {
            personal_goal: self
                .goal_plan_file
                .as_deref()
                .map(bounded_json)
                .transpose()?,
            harness: crate::harness::HarnessSelection {
                fixed: self.harness,
                read_only: self.checkout.is_some(),
                workspace: self.checkout.map(std::fs::canonicalize).transpose()?,
                ..Default::default()
            },
            coding: None,
            constraints: vec![],
            goal: self.goal,
            requirements: self.requirements,
            directories,
            web_origins: self.web_origins,
            completion: match self.completion {
                CompletionArg::HumanReview => CompletionPolicy::HumanReview,
                CompletionArg::OnDelivery => CompletionPolicy::OnDelivery,
            },
            budget: WorkBudget {
                max_model_calls: self.max_model_calls,
                max_tokens: self.max_tokens,
                max_active_ms: self.max_active_ms,
            },
        })
    }
}
#[derive(Args)]
pub struct MutationArgs {
    pub id: WorkId,
    #[arg(long)]
    pub expected_revision: u64,
    /// Human instruction, answer or reason, preserved as original input.
    #[arg(long)]
    pub text: String,
    /// Reuse this ID, text and revision after a timeout.
    #[arg(long, value_parser = parse_operation)]
    pub operation_id: Option<OperationId>,
}
#[derive(Args)]
pub struct PageArgs {
    pub id: WorkId,
    #[arg(long, default_value_t = 0)]
    pub after: u64,
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
}
#[derive(Args)]
pub struct ArtifactArgs {
    pub id: WorkId,
    pub artifact_id: String,
    #[arg(long)]
    pub version: u64,
}
#[derive(Clone, Copy, ValueEnum)]
pub enum PlanDecision {
    Approve,
    RequestChanges,
}
#[derive(Subcommand)]
pub enum WorkCommands {
    /// List session goals, reviewed plans, remaining rounds and delivery progress.
    Goals {
        session: String,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 16)]
        limit: usize,
    },
    /// Review the plan attached to the observed Work revision.
    ReviewPlan {
        #[command(flatten)]
        request: MutationArgs,
        #[arg(value_enum)]
        decision: PlanDecision,
    },
    Create {
        #[command(flatten)]
        spec: SpecArgs,
        #[arg(long, value_parser = parse_operation)]
        operation_id: Option<OperationId>,
        #[arg(long)]
        related_work: Option<WorkId>,
    },
    List {
        #[arg(long)]
        phase: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Show {
        id: WorkId,
        #[arg(long)]
        follow: bool,
    },
    Events(PageArgs),
    Inputs(PageArgs),
    Attention {
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Decisions(PageArgs),
    Deliveries(PageArgs),
    Cycles(PageArgs),
    Append {
        #[command(flatten)]
        request: MutationArgs,
        #[arg(long, value_enum, default_value = "material")]
        purpose: PurposeArg,
    },
    Revise {
        #[command(flatten)]
        request: MutationArgs,
        #[command(flatten)]
        spec: SpecArgs,
    },
    Pause(MutationArgs),
    Resume(MutationArgs),
    Cancel(MutationArgs),
    Retry(MutationArgs),
    Answer {
        #[command(flatten)]
        request: MutationArgs,
        #[arg(long)]
        attention: u64,
        #[arg(long)]
        expected_attention_revision: u64,
    },
    Accept {
        #[command(flatten)]
        request: MutationArgs,
        #[arg(long)]
        cycle_no: u64,
        #[arg(long)]
        spec_revision: u64,
        #[arg(long)]
        delivery_version: u64,
    },
    Reopen {
        #[command(flatten)]
        request: MutationArgs,
        /// Optional complete ResearchSpec JSON; omitted preserves the previous spec.
        #[arg(long)]
        spec_file: Option<PathBuf>,
    },
    /// Discover saved artifact names, versions, exact pins and provenance.
    Artifacts {
        id: WorkId,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Artifact {
        #[command(flatten)]
        artifact: ArtifactArgs,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536)]
        limit: usize,
    },
    Export {
        #[command(flatten)]
        artifact: ArtifactArgs,
        /// Explicit path; existing files are never overwritten.
        #[arg(long)]
        output: PathBuf,
    },
    /// Read a source-addressed body from a RecordPin JSON file.
    Read {
        id: WorkId,
        #[arg(long)]
        pin_file: PathBuf,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536)]
        limit: usize,
    },
}

fn print(value: &impl Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn parse_operation(value: &str) -> Result<OperationId, String> {
    serde_json::from_value(serde_json::json!(value)).map_err(|e| e.to_string())
}
fn operation(id: Option<OperationId>) -> OperationId {
    let id = id.unwrap_or_else(OperationId::new);
    eprintln!("operation_id={id}");
    id
}
fn bounded_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<T> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_COMMAND_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= MAX_COMMAND_BYTES,
        "JSON file exceeds 128 KiB"
    );
    Ok(serde_json::from_slice(&bytes)?)
}
async fn mutate(
    client: &DaemonClient,
    args: MutationArgs,
    action: WorkUserAction,
) -> anyhow::Result<()> {
    let request = WorkCommandRequest {
        operation_id: operation(args.operation_id),
        expected_revision: args.expected_revision,
        text: args.text,
        action,
    };
    print(&client.work_command(args.id, &request).await?)
}
async fn page(client: &DaemonClient, args: PageArgs, resource: &str) -> anyhow::Result<()> {
    let result: WorkQueryResult = client
        .get_json(
            &format!("/v1/work-items/{}/{resource}", args.id),
            &[
                ("after", args.after.to_string()),
                ("limit", args.limit.to_string()),
            ],
        )
        .await?;
    print(&result)
}

pub async fn run(paths: &RuntimePaths, command: WorkCommands) -> anyhow::Result<()> {
    // Mutation IDs are printed before their first HTTP submission. Connecting
    // only checks daemon identity and does not issue the work command.
    let client = DaemonClient::connect_or_start(paths).await?;
    match command {
        WorkCommands::Create {
            spec,
            operation_id,
            related_work,
        } => {
            let request = WorkCreateRequest {
                related_artifacts: vec![],
                operation_id: operation(operation_id),
                spec: spec.spec()?,
                related_work,
            };
            print(&client.work_create(&request).await?)
        }
        WorkCommands::Goals {
            session,
            after,
            limit,
        } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(after) = after {
                query.push(("after", after));
            }
            print(
                &client
                    .get_json::<Page<SessionGoal>>(
                        &format!(
                            "/v1/sessions/{}/goals",
                            DaemonClient::path_segment(&session)?
                        ),
                        &query,
                    )
                    .await?,
            )
        }
        WorkCommands::ReviewPlan { request, decision } => {
            mutate(
                &client,
                request,
                WorkUserAction::ReviewPlan {
                    approved: matches!(decision, PlanDecision::Approve),
                },
            )
            .await
        }
        WorkCommands::List {
            phase,
            after,
            limit,
        } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(phase) = phase {
                query.push(("phase", phase));
            }
            if let Some(after) = after {
                query.push(("after", after));
            }
            print(
                &client
                    .get_json::<WorkQueryResult>("/v1/work-items", &query)
                    .await?,
            )
        }
        WorkCommands::Show { id, follow } => {
            print(
                &client
                    .get_json::<WorkQueryResult>(&format!("/v1/work-items/{id}"), &[])
                    .await?,
            )?;
            if follow {
                follow_work(&client, id).await?;
            }
            Ok(())
        }
        WorkCommands::Events(args) => page(&client, args, "events").await,
        WorkCommands::Inputs(args) => page(&client, args, "inputs").await,
        WorkCommands::Decisions(args) => page(&client, args, "attention").await,
        WorkCommands::Deliveries(args) => page(&client, args, "deliveries").await,
        WorkCommands::Cycles(args) => page(&client, args, "cycles").await,
        WorkCommands::Attention { after, limit } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(after) = after {
                query.push(("after", after));
            }
            print(
                &client
                    .get_json::<WorkQueryResult>("/v1/attention", &query)
                    .await?,
            )
        }
        WorkCommands::Append { request, purpose } => {
            mutate(
                &client,
                request,
                WorkUserAction::Append {
                    purpose: match purpose {
                        PurposeArg::Instruction => InputPurpose::Instruction,
                        PurposeArg::Material => InputPurpose::Material,
                    },
                },
            )
            .await
        }
        WorkCommands::Revise { request, spec } => {
            mutate(
                &client,
                request,
                WorkUserAction::Revise { spec: spec.spec()? },
            )
            .await
        }
        WorkCommands::Pause(args) => mutate(&client, args, WorkUserAction::Pause).await,
        WorkCommands::Resume(args) => mutate(&client, args, WorkUserAction::Resume).await,
        WorkCommands::Cancel(args) => mutate(&client, args, WorkUserAction::Cancel).await,
        WorkCommands::Retry(args) => mutate(&client, args, WorkUserAction::Retry).await,
        WorkCommands::Answer {
            request,
            attention,
            expected_attention_revision,
        } => {
            mutate(
                &client,
                request,
                WorkUserAction::Answer {
                    attention,
                    expected_attention_revision,
                },
            )
            .await
        }
        WorkCommands::Accept {
            request,
            cycle_no,
            spec_revision,
            delivery_version,
        } => {
            mutate(
                &client,
                request,
                WorkUserAction::Accept {
                    cycle_no,
                    spec_revision,
                    delivery_version,
                },
            )
            .await
        }
        WorkCommands::Reopen { request, spec_file } => {
            mutate(
                &client,
                request,
                WorkUserAction::Reopen {
                    spec: spec_file.as_deref().map(bounded_json).transpose()?,
                },
            )
            .await
        }
        WorkCommands::Artifacts { id, after, limit } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(after) = after {
                query.push(("after", after));
            }
            print(
                &client
                    .get_json::<Page<ContentRecord>>(
                        &format!("/v1/work-items/{id}/artifacts"),
                        &query,
                    )
                    .await?,
            )
        }
        WorkCommands::Artifact {
            artifact,
            offset,
            limit,
        } => print(&artifact_page(&client, &artifact, offset, limit).await?),
        WorkCommands::Export { artifact, output } => export(&client, &artifact, &output).await,
        WorkCommands::Read {
            id,
            pin_file,
            offset,
            limit,
        } => {
            let body = ContentRequest {
                pin: bounded_json(&pin_file)?,
                offset,
                limit,
            };
            print(
                &client
                    .post_json::<mmdb::context::PayloadPage, _>(
                        &format!("/v1/work-items/{id}/content"),
                        &body,
                    )
                    .await?,
            )
        }
    }
}
async fn follow_work(client: &DaemonClient, id: WorkId) -> anyhow::Result<()> {
    let mut cursor = 0;
    let observation = async {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let result: WorkQueryResult = client
                .get_json(
                    "/v1/work-items/changes",
                    &[("after", cursor.to_string()), ("limit", "200".into())],
                )
                .await?;
            let WorkQueryResult::Events(page) = result else {
                anyhow::bail!("invalid changes response");
            };
            let changed = page.items.iter().any(|e| e.work_id == id);
            if let Some(event) = page.items.last() {
                cursor = cursor.max(event.change_cursor);
            }
            if let Some(next) = page.next {
                cursor = cursor.max(next);
            }
            if changed {
                print(
                    &client
                        .get_json::<WorkQueryResult>(&format!("/v1/work-items/{id}"), &[])
                        .await?,
                )?;
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! { result = observation => result, result = tokio::signal::ctrl_c() => { result?; Ok(()) } }
}
fn artifact_path(args: &ArtifactArgs) -> anyhow::Result<String> {
    anyhow::ensure!(
        !args.artifact_id.is_empty()
            && args.artifact_id.len() <= 128
            && args
                .artifact_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid artifact ID"
    );
    Ok(format!(
        "/v1/work-items/{}/artifacts/{}",
        args.id, args.artifact_id
    ))
}
async fn artifact_page(
    client: &DaemonClient,
    args: &ArtifactArgs,
    offset: u64,
    limit: usize,
) -> anyhow::Result<ArtifactResponse> {
    client
        .get_json(
            &artifact_path(args)?,
            &[
                ("version", args.version.to_string()),
                ("offset", offset.to_string()),
                ("limit", limit.to_string()),
            ],
        )
        .await
}
async fn export(
    client: &DaemonClient,
    args: &ArtifactArgs,
    output: &std::path::Path,
) -> anyhow::Result<()> {
    let first = artifact_page(client, args, 0, 65536).await?;
    let expected_pin = first.record.pin.clone();
    let expected_hash = first.record.sha256.clone();
    let expected_bytes = first.record.bytes as u64;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .await
        .context("cannot create export destination (existing files are preserved)")?;
    let result = async {
        let mut current = first;
        let mut offset = 0u64;
        let mut hash = Sha256::new();
        loop {
            anyhow::ensure!(
                current.record.pin == expected_pin
                    && current.record.sha256 == expected_hash
                    && current.record.bytes as u64 == expected_bytes
                    && current.page.total_bytes == expected_bytes,
                "artifact version changed during export"
            );
            hash.update(&current.page.bytes);
            file.write_all(&current.page.bytes).await?;
            offset += current.page.bytes.len() as u64;
            match current.page.next_offset {
                Some(next) => {
                    anyhow::ensure!(
                        next == offset && next < expected_bytes && !current.page.bytes.is_empty(),
                        "invalid artifact continuation"
                    );
                    current = artifact_page(client, args, next, 65536).await?;
                }
                None => break,
            }
        }
        anyhow::ensure!(
            offset == expected_bytes && format!("{:x}", hash.finalize()) == expected_hash,
            "artifact digest mismatch"
        );
        file.flush().await?;
        file.sync_all().await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    drop(file);
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(output).await;
        return Err(error);
    }
    print(
        &serde_json::json!({"output":output,"bytes":expected_bytes,"sha256":expected_hash,"pin":expected_pin}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[test]
    fn cli_requires_explicit_control_revision_and_preserves_operation_identity() {
        let id = WorkId::new().to_string();
        let operation = OperationId::new().to_string();
        let args = [
            "miumiu",
            "work",
            "--data-root",
            "/tmp/isolated-work",
            "pause",
            &id,
            "--expected-revision",
            "17",
            "--text",
            "hold for review",
            "--operation-id",
            &operation,
        ];
        let parsed = crate::transport::cli::Cli::try_parse_from(args).unwrap();
        let crate::transport::cli::Commands::Work {
            subcommand: WorkCommands::Pause(request),
            data_root,
        } = parsed.command
        else {
            panic!()
        };
        assert_eq!(request.expected_revision, 17);
        assert_eq!(request.operation_id.unwrap().to_string(), operation);
        assert_eq!(data_root, Some(PathBuf::from("/tmp/isolated-work")));
        assert!(crate::transport::cli::Cli::try_parse_from([
            "miumiu", "work", "pause", &id, "--text", "hold"
        ])
        .is_err());
        assert!(crate::transport::cli::Cli::try_parse_from([
            "miumiu", "work", "create", "--goal", "research"
        ])
        .is_err());
    }
}
