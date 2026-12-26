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
use miumiu_contracts::{
    harness::SessionHarnessUpdate,
    permission::{ApprovalDecision, InteractionMode, RuntimeMode},
};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Args, Default)]
pub struct SelectionArgs {
    /// Require this exact profile, or omit for automatic routing.
    #[arg(long)]
    profile: Option<String>,
    /// Explicitly authorize a read-only review (plan mode) in this checkout.
    #[arg(long)]
    checkout: Option<PathBuf>,
    /// Require per-action approval for writes (approval-required mode). An
    /// external agent decides which of its actions to ask about and may edit
    /// files or run commands without asking, in any mode; MiuMiu answers only
    /// what it asks, by this mode.
    #[arg(long)]
    approve_writes: bool,
    /// Include currently visible and authorized conversation history.
    #[arg(long)]
    disclose_history: bool,
    /// Include your standing orders (personal memories are never disclosed).
    #[arg(long)]
    disclose_standing_orders: bool,
}
impl SelectionArgs {
    fn selection(self) -> HarnessSelection {
        HarnessSelection {
            fixed: self.profile,
            interaction_mode: self.checkout.is_some().then_some(InteractionMode::Plan),
            workspace: self.checkout,
            runtime_mode: self.approve_writes.then_some(RuntimeMode::ApprovalRequired),
            disclose_history: self.disclose_history,
            disclose_standing_orders: self.disclose_standing_orders,
            ..Default::default()
        }
    }
}

#[derive(Subcommand)]
pub enum HarnessCommands {
    /// List validated, versioned local harness profiles.
    Profiles,
    /// Validate and save a JSON profile. Supply revision 0 to create one.
    SaveProfile { file: PathBuf },
    /// Evaluate availability and capability without starting a run.
    Candidates {
        #[command(flatten)]
        selection: SelectionArgs,
    },
    /// Submit and return the durable admission receipt. Prints the id the
    /// message is sent with (`message_id=`), which `receipt` and `withdraw`
    /// take; reuse --message-id on retry.
    Submit {
        session: String,
        text: String,
        #[arg(long)]
        message_id: Option<String>,
        #[arg(long, value_enum, default_value = "followup")]
        input_kind: crate::harness::inbox::InputKind,
        #[command(flatten)]
        selection: SelectionArgs,
    },
    /// Retrieve a previously accepted input by its message id without
    /// resubmitting it.
    Receipt { session: String, message_id: String },
    /// Withdraw a message still queued in SESSION by the id it was sent with
    /// (`submit` prints it): it starts no turn. Fails once it no longer waits
    /// (its turn started, or it was withdrawn); a running turn is not
    /// cancelled.
    Withdraw { session: String, message_id: String },
    /// Read this session's actual executor, latest attempt and preference.
    Session { session: String },
    /// Prefer a profile in automatic routing, keeping the session's modes.
    /// Omit PROFILE to clear.
    Prefer {
        session: String,
        profile: Option<String>,
    },
    /// Recheck the original external receipt after a daemon restart.
    Observe(AttemptArgs),
    /// Have the reply of a turn that waits to be saved into the conversation
    /// tried now ("Try now"): no sooner than five seconds after its last
    /// try, and not counted toward the tries allowed. Fails when no reply of
    /// the attempt waits.
    RetryProjection(AttemptArgs),
    /// Stop waiting for the reply of a turn that waits to be saved into the
    /// conversation ("Stop waiting"): a reply already being given up is given
    /// up without another try; any other is tried once more and kept if that
    /// works, else the turn ends failed without it. Once the turn ends, the
    /// next message starts. Fails when no reply of the attempt waits, or the
    /// reply is already in the conversation.
    AbandonProjection(AttemptArgs),
    /// Inspect the durable routing decision and current execution authority.
    Show { run: String },
    /// Inspect a specific historical attempt at its dispatch fence.
    Attempt(AttemptArgs),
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
        #[command(flatten)]
        attempt: AttemptArgs,
        #[arg(long)]
        control_revision: u64,
        #[arg(long)]
        command_id: Option<String>,
        #[command(subcommand)]
        action: Action,
    },
}

#[derive(Args)]
pub struct AttemptArgs {
    pub run: String,
    pub attempt: String,
    #[arg(long)]
    pub fence: u64,
}
impl AttemptArgs {
    fn key(self) -> AttemptKey {
        AttemptKey {
            run_id: self.run,
            attempt_id: self.attempt,
            fence: self.fence,
        }
    }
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
            } => Self::Decide {
                approval_id,
                action_digest,
                decision: ApprovalDecision::Accept,
            },
            Action::Deny {
                approval_id,
                action_digest,
            } => Self::Decide {
                approval_id,
                action_digest,
                decision: ApprovalDecision::Decline,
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
fn key(run_id: String, attempt_id: String, fence: u64) -> AttemptKey {
    AttemptKey {
        run_id,
        attempt_id,
        fence,
    }
}

pub async fn run(paths: &RuntimePaths, cmd: HarnessCommands) -> anyhow::Result<()> {
    let client = DaemonClient::connect_or_start(paths).await?;
    let segment = crate::daemon::protocol::path_segment;
    let value: Value = match cmd {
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
            message_id,
            input_kind,
            selection,
        } => {
            let mut submission = ChatSubmission::new(text.clone(), text);
            if let Some(id) = message_id {
                submission.message_id = id;
            }
            eprintln!("message_id={}", submission.message_id);
            submission.input_kind = input_kind;
            submission.harness = selection.selection();
            client.admit_chat(&session, &submission).await?
        }
        HarnessCommands::Receipt {
            session,
            message_id,
        } => {
            client
                .get_json(
                    &format!(
                        "/v1/sessions/{}/receipts/{}",
                        segment(&session)?,
                        segment(&message_id)?
                    ),
                    &[],
                )
                .await?
        }
        HarnessCommands::Withdraw { session, message_id } => {
            let path = format!("/v1/sessions/{}/receipts/{}/withdraw", segment(&session)?, segment(&message_id)?);
            let reply: Value = client.post_json(&path, &serde_json::json!({})).await?;
            anyhow::ensure!(
                reply["status"] == "withdrawn",
                "message {message_id} no longer waits to start a turn: it started, or was withdrawn"
            );
            reply
        }
        HarnessCommands::Session { session } => {
            serde_json::to_value(client.session_harness(&session).await?)?
        }
        HarnessCommands::Prefer { session, profile } => {
            let update = SessionHarnessUpdate { preference: Some(profile), ..Default::default() };
            serde_json::to_value(client.update_session_harness(&session, &update).await?)?
        }
        HarnessCommands::Attempt(args) => {
            client.post_json("/v1/harness/attempts/show", &args.key()).await?
        }
        HarnessCommands::Observe(args) => {
            client.post_json("/v1/harness/attempts/observe", &args.key()).await?
        }
        HarnessCommands::RetryProjection(args) => {
            client.post_json("/v1/harness/attempts/retry-projection", &args.key()).await?
        }
        HarnessCommands::AbandonProjection(args) => {
            client.post_json("/v1/harness/attempts/abandon-projection", &args.key()).await?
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
                    .post_json("/v1/harness/attempts/show", &key(run, attempt_id, fence))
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
            attempt,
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
                        key: attempt.key(),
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
