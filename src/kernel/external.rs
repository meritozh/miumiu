//! A native agent runs outside the tree actor. Its only authority to submit
//! comes from the actor's acknowledgement of a durable, scoped Intent.
use super::{
    ports::{Clock, ExternalAgent, ExternalEnd, ExternalSpec, ExternalTarget, Observed},
    tree::Mailbox,
    Error, Result,
};
use futures::FutureExt;
use miumiu_contracts::harness::NativeBinding;
use miumiu_core::{
    brief::{brief, Bounds, Brief, Disclosure, Export, Goal, Purpose, SourcePin},
    decide::{Event, ExternalResult, Rejection, SessionView},
    entry::{
        Author, Entry, Execution, ExternalUpdate, Intent, Outcome, Part, ResourceClaim, ToolPolicy,
        Usage,
    },
    permission::{acts_unasked, InteractionMode, Reach},
    session::{AgentRef, BlobRef, CallId, Digest, EffectKey, SessionKind, SessionSpec, Turn},
    EffectClass,
};
use mmdb::CommitCursor;
use std::{panic::AssertUnwindSafe, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) struct Worker {
    turn: Turn,
    session: SessionSpec,
    input: Result<Disclosure>,
    previous: Option<Continuation>,
    self_contained: bool,
    shutdown: CancellationToken,
    agent: Arc<dyn ExternalAgent>,
    mailbox: Mailbox,
    visibility: watch::Receiver<CommitCursor>,
    epoch: CommitCursor,
    stop: CancellationToken,
    clock: Arc<dyn Clock>,
    deadline: Option<u64>,
}

fn package(view: &SessionView, spec: &SessionSpec, task: Option<Export<'_>>) -> Result<Disclosure> {
    let visible = &view.window[view
        .window
        .partition_point(|r| r.seq < view.head.spec.visible_from)..];
    let grants = task.map(|e| e.pin.clone());
    Ok(brief(
        Brief {
            goal: task.map_or(Goal::Owner, Goal::Delegated),
            output_contract: "Report findings, evidence, observed effects and caveats.",
            bounds: Bounds {
                cwd: &spec.cwd,
                mode: spec.mode_ceiling,
                forbidden: &[],
            },
            grants: grants.as_slice(),
            excerpts: &[],
            max_owner_quotes: 0,
        },
        visible,
    )
    .map_err(anyhow::Error::from)?)
}

/// A model proposal does not authorize exporting arbitrary prose. The
/// initial grant is limited to a verbatim part of the current Owner task.
pub(super) fn child_brief(parent: &SessionView, spec: &SessionSpec, task: &str) -> Result<String> {
    let (seq, parts) = parent
        .window
        .iter()
        .rev()
        .take_while(|r| r.turn == parent.state.last_turn && r.seq >= parent.head.spec.visible_from)
        .find_map(|r| match &r.entry {
            Entry::Input {
                author: Author::Owner,
                parts,
                ..
            } => Some((r.seq, parts)),
            _ => None,
        })
        .ok_or(Rejection::Denied)?;
    let text = parts
        .iter()
        .find_map(|part| match part {
            Part::Text(text) if text == task => Some(text),
            _ => None,
        })
        .ok_or(Rejection::Denied)?;
    let pin = SourcePin {
        source: format!("{}:{seq}", parent.head.spec.id.0),
        purpose: Purpose::Task,
        content: BlobRef::of(text.as_bytes()),
    };
    package(parent, spec, Some(Export { pin: &pin, text }))
        .map(|d| d.prompt)
        .map_err(|_| Rejection::Denied.into())
}

fn first_prompt(view: &SessionView) -> Result<Disclosure> {
    if !matches!(view.head.spec.kind, SessionKind::Child { .. }) {
        return package(view, &view.head.spec, None);
    }
    // Reuse the committed Child bytes. The child's delivery cursor is local.
    let input = view.window.last().ok_or(Rejection::InvalidInput)?;
    let Entry::Input {
        author: Author::ChildBrief,
        parts,
        ..
    } = &input.entry
    else {
        return Err(Rejection::InvalidInput.into());
    };
    let [Part::Text(prompt)] = parts.as_slice() else {
        return Err(Rejection::InvalidInput.into());
    };
    Ok(Disclosure {
        prompt: prompt.clone(),
        through: input.seq,
    })
}

/// Only the immediately preceding completed turn of this audience is a
/// candidate. An interrupted or refused attempt invalidates continuation.
struct Continuation {
    binding: NativeBinding,
    boundary: Digest,
    delta: Result<Disclosure, miumiu_core::brief::DisclosureError>,
}

impl Continuation {
    fn from_view(view: &SessionView, epoch: CommitCursor) -> Option<Self> {
        let spec = &view.head.spec;
        let prior = view.active()?.id.checked_sub(1)?;
        if prior == 0 || !matches!(spec.kind, SessionKind::Chat) {
            return None;
        }
        let visible = &view.window[view.window.partition_point(|r| r.seq < spec.visible_from)..];
        let start = visible
            .iter()
            .rposition(|r| r.turn == prior && matches!(r.entry, Entry::Input { .. }))?;
        let last = &visible[start..];
        let mut records = last.iter().filter(|r| r.turn == prior);
        let intent = records.find_map(|r| match &r.entry {
            Entry::Intent(intent) => Some(intent),
            _ => None,
        })?;
        let Entry::ExternalPrompt {
            call,
            through,
            visibility,
            ..
        } = records.next()?.entry
        else {
            return None;
        };
        if call != intent.call
            || visibility != epoch.0
            || through < spec.visible_from
            || !matches!(&records.next()?.entry, Entry::External { call: c, update: ExternalUpdate::Accepted { .. } } if *c == call)
            || !records.any(|r| {
                matches!(
                    r.entry,
                    Entry::TurnEnd {
                        outcome: Outcome::Completed,
                        ..
                    }
                )
            })
        {
            return None;
        }
        Some(Self {
            binding: NativeBinding {
                native_thread_id: intent.policy.target.clone(),
                turn_id: intent.key?.0.to_string(),
                profile_rev: intent.policy.revision.clone(),
                storage_id: String::new(),
            },
            boundary: intent.policy.boundary,
            delta: miumiu_core::brief::delta(visible, through),
        })
    }
}

impl Worker {
    pub fn new(
        view: &SessionView,
        agent: Arc<dyn ExternalAgent>,
        mailbox: Mailbox,
        mut visibility: watch::Receiver<CommitCursor>,
        stop: CancellationToken,
        clock: Arc<dyn Clock>,
        shutdown: CancellationToken,
    ) -> Self {
        let epoch = *visibility.borrow_and_update();
        let turn = view.active().expect("committed turn");
        Self {
            session: view.head.spec.clone(),
            turn: turn.id,
            input: first_prompt(view),
            previous: Continuation::from_view(view, epoch),
            self_contained: turn.self_contained,
            agent,
            mailbox,
            visibility,
            epoch,
            stop,
            clock,
            deadline: turn.budget.deadline_ms,
            shutdown,
        }
    }

    pub async fn run(mut self) {
        let mut exchange = Exchange::default();
        let result = self.execute(&mut exchange).await;
        let event = exchange.settle(result, self.stop.is_cancelled());
        let mut result = self.mailbox.report(self.turn, event).await;
        if matches!(
            result,
            Err(Error::Rejected(Rejection::Stale | Rejection::Busy))
        ) && exchange.binding.is_some()
        {
            // A purge won the writer race or a responder disappeared.
            // A writable attempt may still have affected the workspace.
            let event = Event::ExternalEnd(exchange.revoked(), exchange.usage);
            result = self.mailbox.report(self.turn, event).await;
        }
        if let Err(error) = result {
            if !self.shutdown.is_cancelled() {
                tracing::error!(%error, "external turn could not settle");
                self.shutdown.cancel();
            }
        }
    }

    async fn execute(&mut self, exchange: &mut Exchange) -> Result<ExternalEnd> {
        let AgentRef::External { profile } = &self.session.agent else {
            return Err(Rejection::Denied.into());
        };
        let reach = Reach::of(&self.session.features);
        let mode = self.session.mode_ceiling;
        if !self
            .session
            .features
            .contains_feature_id(miumiu_core::profiles::WORKSPACE_READ)
            || (!reach.write && mode.interaction != InteractionMode::Plan)
            || (acts_unasked(false, &mode) && !(reach.shell && reach.web))
        {
            return Err(Rejection::Denied.into());
        }
        let target = ExternalTarget {
            profile: profile.clone(),
            cwd: self.session.cwd.clone(),
            mode,
        };
        let probe = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Ok(ExternalEnd::Cancelled),
            _ = self.visibility.changed() => return Err(Rejection::Stale.into()),
            result = self.agent.probe(&target) => result?,
        };
        let mut spec = ExternalSpec {
            target,
            reach,
            probe,
            key: EffectKey(Uuid::new_v4()),
        };
        if let Some(previous) = &self.previous {
            if spec.probe.resumable && previous.boundary == self.boundary(&spec)? {
                let delta = previous
                    .delta
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let end = self
                    .prompt(exchange, &spec, Some(&previous.binding), delta)
                    .await?;
                if !matches!(end, ExternalEnd::ResumeRefused { .. })
                    || !self.self_contained
                    || exchange.binding.is_some()
                    || self.stop.is_cancelled()
                {
                    return Ok(end);
                }
                // No Prepared, no prompt. Only an explicitly independent
                // Owner task can open a fresh thread, with a fresh key.
                spec.key = EffectKey(Uuid::new_v4());
            }
        }
        let input = self.input.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
        self.prompt(exchange, &spec, None, input).await
    }

    async fn prompt(
        &self,
        exchange: &mut Exchange,
        spec: &ExternalSpec,
        binding: Option<&NativeBinding>,
        input: &Disclosure,
    ) -> Result<ExternalEnd> {
        if self.stop.is_cancelled() || *self.visibility.borrow() != self.epoch {
            return Err(Rejection::Stale.into());
        }
        let (events, stream) = mpsc::channel(16);
        let prompt = self.agent.prompt(
            spec,
            binding,
            Disclosure {
                prompt: input.prompt.clone(),
                through: input.through,
            },
            events,
            self.stop.clone(),
        );
        let driver = AssertUnwindSafe(prompt).catch_unwind();
        let mut visibility = self.visibility.clone();
        let run = async {
            let (end, observed) = tokio::join!(driver, exchange.pump(self, spec, input, stream));
            observed?;
            Ok(end.map_err(|_| anyhow::anyhow!("external agent panicked"))??)
        };
        tokio::pin!(run);
        tokio::select! {
            end = &mut run => end,
            _ = visibility.changed() => { self.stop.cancel(); run.await },
        }
    }

    fn intent(
        &self,
        spec: &ExternalSpec,
        input: &Disclosure,
        binding: &NativeBinding,
    ) -> Result<Intent> {
        if binding.profile_rev != spec.probe.profile_rev
            || binding.turn_id != spec.key.0.to_string()
            || self.stop.is_cancelled()
            || self.deadline.is_some_and(|d| d <= self.clock.now_ms())
        {
            return Err(Rejection::Denied.into());
        }
        let writable = spec.target.mode.interaction != InteractionMode::Plan;
        Ok(Intent {
            call: CallId(Uuid::now_v7()),
            attempt: 1,
            key: Some(spec.key),
            effect: if writable {
                EffectClass::NonIdempotentWrite
            } else {
                EffectClass::ReadOnly
            },
            claim: writable.then(|| ResourceClaim::Workspace(self.session.cwd.clone())),
            policy: ToolPolicy {
                execution: if writable {
                    Execution::AcpWritable
                } else {
                    Execution::AcpReadOnly
                },
                tool: spec.target.profile.clone(),
                args_digest: BlobRef::of(input.prompt.as_bytes()).0,
                target: binding.native_thread_id.clone(),
                revision: binding.profile_rev.clone(),
                boundary: self.boundary(spec)?,
                permitted: true,
                receiver_guarantee: None,
            },
        })
    }

    fn boundary(&self, spec: &ExternalSpec) -> Result<Digest> {
        let bytes = serde_json::to_vec(&(
            self.session.id,
            &self.session.project,
            &self.session.features,
            self.session.epoch,
            self.epoch.0,
            &self.session.agent,
            &spec.target.cwd,
            spec.target.mode,
            &spec.probe.profile_rev,
            &spec.probe.checkout_rev,
        ))
        .map_err(anyhow::Error::from)?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }
}

#[derive(Default)]
struct Exchange {
    binding: Option<NativeBinding>,
    accepted: bool,
    writable: bool,
    widened: bool,
    draft: String,
    next_draft: Option<Instant>,
    usage: Usage,
}

impl Exchange {
    async fn pump(
        &mut self,
        worker: &Worker,
        spec: &ExternalSpec,
        input: &Disclosure,
        mut stream: mpsc::Receiver<Observed>,
    ) -> Result<()> {
        while let Some(event) = stream.recv().await {
            if let Err(error) = self.observe(worker, spec, input, event).await {
                worker.stop.cancel();
                return Err(error);
            }
        }
        Ok(())
    }

    async fn observe(
        &mut self,
        worker: &Worker,
        spec: &ExternalSpec,
        input: &Disclosure,
        event: Observed,
    ) -> Result<()> {
        let mailbox = &worker.mailbox;
        let turn = worker.turn;
        let update = match event {
            Observed::Prepared { binding, permit } if self.binding.is_none() => {
                let intent = worker.intent(spec, input, &binding)?;
                self.writable = intent.policy.execution == Execution::AcpWritable;
                mailbox
                    .report(
                        turn,
                        Event::ExternalPrompt {
                            intent,
                            input: Disclosure {
                                prompt: input.prompt.clone(),
                                through: input.through,
                            },
                            visibility: worker.epoch.0,
                        },
                    )
                    .await?;
                self.binding = Some(binding);
                if *worker.visibility.borrow() != worker.epoch
                    || worker.stop.is_cancelled()
                    || worker.deadline.is_some_and(|d| d <= worker.clock.now_ms())
                {
                    return Err(Rejection::Stale.into());
                }
                let _ = permit.send(());
                return Ok(());
            }
            Observed::Accepted {
                binding,
                message_id,
            } if self.binding.as_ref() == Some(&binding) && !self.accepted => {
                self.accepted = true;
                ExternalUpdate::Accepted { message_id }
            }
            Observed::Prepared { .. } | Observed::Accepted { .. } => {
                return Err(Rejection::CallMismatch.into())
            }
            _ if !self.accepted => return Err(Rejection::CallMismatch.into()),
            Observed::Draft { text } => {
                if worker.stop.is_cancelled() {
                    return Ok(());
                }
                // Keep only a bounded live preview even when a peer keeps
                // replacing earlier chunks. The terminal text is authoritative.
                const PREVIEW: usize = 64 * 1024;
                if self.draft.len() == PREVIEW {
                    return Ok(());
                }
                self.draft
                    .push_str(&text[..text.floor_char_boundary(PREVIEW - self.draft.len())]);
                let now = Instant::now();
                if self.next_draft.is_none_or(|at| now >= at) {
                    self.next_draft = Some(now + Duration::from_secs(1));
                    mailbox
                        .report(turn, Event::Draft(self.draft.clone()))
                        .await?;
                }
                return Ok(());
            }
            Observed::Usage {
                input_tokens,
                output_tokens,
            } => {
                self.usage = Usage {
                    input_tokens: Some(input_tokens),
                    output_tokens: Some(output_tokens),
                    total_tokens: input_tokens.checked_add(output_tokens),
                    ..Usage::default()
                };
                ExternalUpdate::Usage(self.usage)
            }
            Observed::Activity { call } => ExternalUpdate::Activity {
                id: call.id,
                kind: call.kind,
                title: call.title,
                status: call.status,
                locations: call.locations,
            },
            Observed::ContextUsage { used, size } => ExternalUpdate::ContextUsage { used, size },
            Observed::Decided {
                id,
                description,
                allowed,
            } => ExternalUpdate::Decided {
                id,
                description,
                allowed,
            },
            Observed::Permission { ask, answer } => {
                if worker.stop.is_cancelled() {
                    return Ok(());
                }
                mailbox
                    .report(
                        turn,
                        Event::External(ExternalUpdate::Requested {
                            id: ask.id.clone(),
                            digest: ask.digest.clone(),
                        }),
                    )
                    .await?;
                return mailbox.permission(turn, ask, answer).await;
            }
            Observed::Widened { reason } => {
                self.widened = true;
                ExternalUpdate::Widened { reason }
            }
        };
        mailbox.report(turn, Event::External(update)).await
    }

    fn revoked(&self) -> ExternalResult {
        if self.writable || self.widened {
            ExternalResult::Uncertain
        } else {
            ExternalResult::Cancelled
        }
    }

    fn settle(&self, result: Result<ExternalEnd>, stopped: bool) -> Event {
        let Some(expected) = &self.binding else {
            let outcome = match result {
                Ok(ExternalEnd::Cancelled) => Outcome::Cancelled,
                Ok(ExternalEnd::NotStarted { reason } | ExternalEnd::ResumeRefused { reason }) => {
                    Outcome::Failed(reason)
                }
                Err(error) => Outcome::Failed(error.to_string()),
                _ => Outcome::Failed("agent did not prepare a submission".into()),
            };
            return Event::Finish(outcome, self.usage);
        };
        let end = match result {
            _ if self.widened => ExternalResult::Uncertain,
            Ok(ExternalEnd::NeedsReconciliation { .. }) => ExternalResult::Uncertain,
            Ok(ExternalEnd::Cancelled) => ExternalResult::Cancelled,
            Ok(ExternalEnd::Failed { reason } | ExternalEnd::NotStarted { reason }) => {
                ExternalResult::Failed(reason)
            }
            Ok(ExternalEnd::Answered { text, binding })
                if !stopped && self.accepted && &binding == expected && !text.trim().is_empty() =>
            {
                ExternalResult::Answered(text)
            }
            _ => self.revoked(),
        };
        Event::ExternalEnd(end, self.usage)
    }
}
