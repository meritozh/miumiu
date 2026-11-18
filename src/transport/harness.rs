//! Daemon client for durable harness receipts, observation and fenced control.
use crate::{
    daemon::{
        client::{ChatSubmission, DaemonClient},
        harness::{BoundCommand, HarnessRunView},
    },
    harness::{
        ledger::{AttemptKey, AttemptPhase, ControlAction, ControlCommand},
        HarnessSelection,
    },
    memory::paths::RuntimePaths,
};
use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Args, Default)]
pub struct SelectionArgs {
    /// Require this exact profile, or omit for automatic routing.
    #[arg(long)]
    profile: Option<String>,
    /// Authorize one child execution by the specified profile in this checkout.
    #[arg(long,requires_all=["delegate_task","checkout"])]
    delegate_profile: Option<String>,
    /// The exact task approved for this child.
    #[arg(long, requires = "delegate_profile")]
    delegate_task: Option<String>,
    /// Copy only eligible settled parent facts into the child.
    #[arg(long, requires = "delegate_profile")]
    delegate_fork: bool,
    /// Explicitly authorize a read-only review in this checkout.
    #[arg(long)]
    checkout: Option<PathBuf>,
    /// Require per-action approval for writes.
    #[arg(long)]
    approve_writes: bool,
    /// Include currently visible and authorized conversation history.
    #[arg(long)]
    disclose_history: bool,
    /// Include personal instructions and approved memory evidence.
    #[arg(long)]
    disclose_preferences: bool,
    /// Disclose this exact personal memory RecordPin (JSON); repeat for multiple pins.
    #[arg(long="preference-source",value_parser=parse_pin)]
    preference_sources: Vec<mmdb::context::RecordPin>,
}
fn parse_pin(input: &str) -> Result<mmdb::context::RecordPin, String> {
    serde_json::from_str(input).map_err(|e| e.to_string())
}
impl SelectionArgs {
    fn selection(self) -> HarnessSelection {
        HarnessSelection {
            delegate: self
                .delegate_profile
                .zip(self.delegate_task)
                .map(|(profile, task)| crate::harness::DelegateGrant {
                    profile,
                    task,
                    fork: self.delegate_fork,
                }),
            fixed: self.profile,
            read_only: self.checkout.is_some(),
            workspace: self.checkout,
            approve_writes: self.approve_writes,
            disclose_history: self.disclose_history,
            disclose_preferences: self.disclose_preferences || !self.preference_sources.is_empty(),
            preference_sources: self.preference_sources,
            ..Default::default()
        }
    }
}

#[derive(Subcommand)]
pub enum HarnessCommands {
    /// Read durable aggregate routing, control, latency and live lease counts.
    Metrics,
    /// List validated, versioned local harness profiles.
    Profiles,
    /// Validate and save a JSON profile. Supply revision 0 to create one.
    SaveProfile { file: PathBuf },
    /// Evaluate availability and capability without starting a run.
    Candidates {
        #[command(flatten)]
        selection: SelectionArgs,
    },
    /// Submit and return the durable admission receipt. Reuse --request-id on retry.
    Submit {
        session: String,
        text: String,
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, value_enum, default_value = "followup")]
        input_kind: crate::harness::inbox::InputKind,
        #[command(flatten)]
        selection: SelectionArgs,
    },
    /// Retrieve a previously accepted input without resubmitting it.
    Receipt { session: String, request_id: String },
    /// Read this session's actual executor, latest attempt and preference.
    Session { session: String },
    /// Prefer a profile in automatic routing. Omit PROFILE to clear.
    Prefer {
        session: String,
        profile: Option<String>,
    },
    /// Recheck the original external receipt after a daemon restart.
    Observe {
        run: String,
        attempt: String,
        #[arg(long)]
        fence: u64,
    },
    /// Inspect the durable routing decision and current execution authority.
    Show { run: String },
    /// Inspect a specific historical attempt at its dispatch fence.
    Attempt {
        run: String,
        attempt: String,
        #[arg(long)]
        fence: u64,
    },
    /// Replay facts after a durable cursor.
    Events {
        run: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 64)]
        limit: usize,
    },
    /// Read a frozen artifact revision from this run.
    Artifact {
        run: String,
        id: String,
        #[arg(long, requires = "fence")]
        attempt: Option<String>,
        #[arg(long, requires = "attempt")]
        fence: Option<u64>,
        #[arg(long)]
        revision: u64,
    },
    /// Send one command bound to an observed attempt and control revision.
    Control {
        run: String,
        attempt: String,
        #[arg(long)]
        fence: u64,
        #[arg(long)]
        control_revision: u64,
        #[arg(long)]
        command_id: Option<String>,
        #[command(subcommand)]
        action: Action,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Outcome {
    Settled,
    Failed,
    Cancelled,
}
#[derive(Subcommand)]
pub enum Action {
    Cancel,
    Approve {
        approval_id: String,
        action_digest: String,
    },
    Deny {
        approval_id: String,
        action_digest: String,
    },
    Handoff {
        profile_id: String,
        reason: String,
    },
    Reconcile {
        #[arg(value_enum)]
        outcome: Outcome,
        evidence: String,
        actor: String,
    },
}
impl From<Action> for ControlAction {
    fn from(value: Action) -> Self {
        match value {
            Action::Cancel => Self::Cancel,
            Action::Approve {
                approval_id,
                action_digest,
            } => Self::Approve {
                approval_id,
                action_digest,
            },
            Action::Deny {
                approval_id,
                action_digest,
            } => Self::Deny {
                approval_id,
                action_digest,
            },
            Action::Handoff { profile_id, reason } => Self::Handoff { profile_id, reason },
            Action::Reconcile {
                outcome,
                evidence,
                actor,
            } => Self::Reconcile {
                outcome: match outcome {
                    Outcome::Settled => AttemptPhase::Settled,
                    Outcome::Cancelled => AttemptPhase::Cancelled,
                    Outcome::Failed => AttemptPhase::Failed,
                },
                evidence,
                actor,
            },
        }
    }
}
pub async fn run(paths: &RuntimePaths, cmd: HarnessCommands) -> anyhow::Result<()> {
    let client = DaemonClient::connect_or_start(paths).await?;
    let segment = DaemonClient::path_segment;
    let value: Value = match cmd {
        HarnessCommands::Metrics => client.get_json("/v1/harness/metrics", &[]).await?,
        HarnessCommands::Profiles => client.get_json("/v1/harness/profiles", &[]).await?,
        HarnessCommands::SaveProfile { file } => {
            let profile: crate::harness::HarnessProfile =
                serde_json::from_slice(&tokio::fs::read(file).await?)?;
            client.post_json("/v1/harness/profiles", &profile).await?
        }
        HarnessCommands::Candidates { selection } => {
            client
                .post_json("/v1/harness/candidates", &selection.selection())
                .await?
        }
        HarnessCommands::Submit {
            session,
            text,
            request_id,
            input_kind,
            selection,
        } => {
            let mut submission = ChatSubmission::new(text.clone(), text);
            if let Some(id) = request_id {
                submission.message_id = id;
            }
            eprintln!("request_id={}", submission.message_id);
            submission.input_kind = input_kind;
            submission.harness = selection.selection();
            client.admit_chat(&session, &submission).await?
        }
        HarnessCommands::Receipt {
            session,
            request_id,
        } => {
            client
                .get_json(
                    &format!(
                        "/v1/sessions/{}/receipts/{}",
                        segment(&session)?,
                        segment(&request_id)?
                    ),
                    &[],
                )
                .await?
        }
        HarnessCommands::Session { session } => {
            serde_json::to_value(client.session_harness(&session).await?)?
        }
        HarnessCommands::Prefer { session, profile } => {
            client.prefer_harness(&session, profile.as_deref()).await?
        }
        HarnessCommands::Attempt {
            run,
            attempt,
            fence,
        } => {
            client
                .post_json(
                    "/v1/harness/attempts/show",
                    &AttemptKey {
                        run_id: run,
                        attempt_id: attempt,
                        fence,
                    },
                )
                .await?
        }
        HarnessCommands::Observe {
            run,
            attempt,
            fence,
        } => {
            client
                .post_json(
                    "/v1/harness/attempts/observe",
                    &AttemptKey {
                        run_id: run,
                        attempt_id: attempt,
                        fence,
                    },
                )
                .await?
        }
        HarnessCommands::Show { run } => {
            client
                .get_json(&format!("/v1/harness/runs/{}", segment(&run)?), &[])
                .await?
        }
        HarnessCommands::Events { run, after, limit } => {
            client
                .get_json(
                    &format!("/v1/harness/runs/{}/events", segment(&run)?),
                    &[("after", after.to_string()), ("limit", limit.to_string())],
                )
                .await?
        }
        HarnessCommands::Artifact {
            run,
            id,
            revision,
            attempt,
            fence,
        } => {
            let view: HarnessRunView = if let Some((attempt_id, fence)) = attempt.zip(fence) {
                client
                    .post_json(
                        "/v1/harness/attempts/show",
                        &AttemptKey {
                            run_id: run,
                            attempt_id,
                            fence,
                        },
                    )
                    .await?
            } else {
                client
                    .get_json(&format!("/v1/harness/runs/{}", segment(&run)?), &[])
                    .await?
            };
            let pin = view
                .artifacts
                .iter()
                .find(|p| p.id == id && p.revision == revision)
                .context("artifact revision is not in this attempt")?;
            client.post_json("/v1/harness/artifacts/read", pin).await?
        }
        HarnessCommands::Control {
            run,
            attempt,
            fence,
            control_revision,
            command_id,
            action,
        } => {
            let command_id = command_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            eprintln!("command_id={command_id}");
            client
                .post_json(
                    "/v1/harness/attempts/control",
                    &BoundCommand {
                        key: AttemptKey {
                            run_id: run,
                            attempt_id: attempt,
                            fence,
                        },
                        command: ControlCommand {
                            command_id,
                            control_revision,
                            action: action.into(),
                        },
                    },
                )
                .await?
        }
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
