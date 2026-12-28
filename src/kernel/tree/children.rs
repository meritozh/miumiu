//! Delegation is a kernel open, never an invocation of the tool handler.
use super::*;
use crate::kernel::Kernel;
use miumiu_core::{
    decide::{delegate, return_child},
    permission::{InteractionMode, RuntimeMode},
    session::SessionKind,
};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    task: String,
    harness: Option<String>,
    runtime_mode: Option<RuntimeMode>,
    #[serde(default)]
    plan: bool,
}

impl Tree {
    pub(super) async fn open_child(
        &mut self,
        parent: SessionId,
        dispatch: builtin::Dispatch,
    ) -> Result<Next> {
        let caller = &self.sessions[&parent];
        let mut spec = caller.view.effective_spec();
        let id = SessionId(Uuid::now_v7());
        let request: Request =
            serde_json::from_value(dispatch.arguments).map_err(|_| Rejection::Denied)?;
        let AgentRef::Builtin { route } = &spec.agent else {
            return Err(Rejection::Denied.into());
        };
        let external = request.harness.filter(|name| name != route);
        if matches!(spec.kind, SessionKind::Child { .. })
            || request.task.trim().is_empty()
            || request.task.len() > miumiu_core::brief::MAX_BYTES
        {
            return Err(Rejection::Denied.into());
        }
        if let Some(runtime) = request.runtime_mode {
            if runtime > spec.mode_ceiling.runtime {
                return Ok(Next::Refused("requested mode exceeds the parent mode"));
            }
            spec.mode_ceiling.runtime = runtime;
            spec.mode_ceiling.requested = Some(runtime);
        }
        if request.plan {
            spec.mode_ceiling.interaction = InteractionMode::Plan;
        }
        let retained: Vec<_> = spec
            .features
            .grants
            .keys()
            .map(|id| id.as_str())
            .filter(|name| *name != miumiu_core::profiles::ORCHESTRATION_DELEGATE)
            .collect();
        spec.features = spec
            .features
            .attenuate("child", &retained)
            .map_err(|_| Rejection::Denied)?;
        spec.id = id;
        spec.disclose_memory = false;
        spec.memory_visible_from = 1;
        spec.kind = SessionKind::Child {
            parent,
            call: dispatch.intent.call,
        };
        spec.forked_from = None;
        spec.visible_from = 1;
        let (input, system) = if let Some(profile) = external {
            if !self.drivers.external.contains_key(&profile) {
                return Ok(Next::Refused("unknown agent profile"));
            }
            spec.agent = AgentRef::External { profile };
            (
                external::child_brief(&caller.view, &spec, &request.task)?,
                String::new(),
            )
        } else {
            (request.task, caller.head.instructions().to_owned())
        };
        let head = Kernel::open_head(&self.drivers, spec, system, None)?;
        let env = Supplied {
            now_ms: self.drivers.clock.now_ms(),
            ids: Ids {
                child: Some(id),
                ..Ids::default()
            },
        };
        let batch = match delegate(
            &caller.view,
            dispatch.intent,
            &head,
            input,
            ReceiptId(Uuid::now_v7()),
            &env,
        ) {
            Ok(batch) => batch,
            Err(Rejection::Exhausted) => {
                return Ok(Next::Refused("child budget exhausted or unmetered"));
            }
            Err(error) => return Err(error.into()),
        };
        let tasks = caller.tasks.child();
        let mut committed = self.writer.commit(batch).await?.into_iter();
        self.sessions
            .get_mut(&parent)
            .unwrap()
            .view
            .apply(committed.next().unwrap())?;
        let (joined, result) = oneshot::channel();
        let mut view = SessionView::new(head.record().clone());
        view.apply(committed.next_back().unwrap())?;
        let mut child = Session {
            head: Arc::new(head),
            view,
            tasks,
            joined: Some(joined),
            approvals: BTreeMap::new(),
            mailbox: Mailbox {
                id,
                tx: self.tx.clone(),
            },
            writer: self.writer.clone(),
            reader: self.reader.clone(),
            drivers: self.drivers.clone(),
        };
        child.start();
        self.sessions.insert(id, child);
        Ok(Next::Child(result))
    }

    pub(super) async fn observe(&mut self, id: SessionId, mut obs: Observation) -> Result<()> {
        let session = self.sessions.get_mut(&id).unwrap();
        let (
            SessionKind::Child { parent, .. },
            Event::Finish(_, usage) | Event::ExternalEnd(_, usage),
        ) = (session.head.spec().kind, &obs.event)
        else {
            return session.observed(obs).await;
        };
        let usage = *usage;
        session.reconcile_stop(&mut obs);
        let end = session.decide(Command::Observed(obs))?;
        let mut settled = session.view.clone();
        settled.apply(end.clone())?;
        let env = Supplied {
            now_ms: self.drivers.clock.now_ms(),
            ids: Ids::default(),
        };
        let returned = return_child(&self.sessions[&parent].view, &settled, &env)?;
        self.commit(vec![end, returned]).await?;
        let child = self.sessions.get_mut(&id).unwrap();
        child.tasks.end_turn();
        child.approvals.clear();
        let _ = child.joined.take().expect("joined child").send(usage);
        Ok(())
    }
}
