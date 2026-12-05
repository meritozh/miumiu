//! Session projection and network subscription. Every delivery carries a local
//! generation; switching sessions rejects all late state from the old reader.
use super::snapshot::ChatSnapshot;
use crate::{
    daemon::{
        client::DaemonClient,
        protocol::{DaemonBootstrap, DaemonEventPayload, SessionSnapshot},
    },
    runtime::conversation::*,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

pub(crate) enum SessionUpdate {
    Loaded(DaemonBootstrap, SessionSnapshot),
    Event(DaemonEventPayload),
    Disconnected(String),
}
pub(crate) struct SessionDelivery {
    pub generation: u64,
    pub update: SessionUpdate,
}

pub(crate) async fn subscribe(
    client: DaemonClient,
    session: String,
    generation: u64,
    tx: mpsc::Sender<SessionDelivery>,
) {
    loop {
        let result = async {
            // Subscribe first so changes during the paged read are buffered.
            let mut stream = client.owned_runtime_events(&session).await?;
            let bootstrap = client.bootstrap().await?;
            let snapshot = client.session(&session).await?;
            if tx
                .send(SessionDelivery {
                    generation,
                    update: SessionUpdate::Loaded(bootstrap, snapshot),
                })
                .await
                .is_err()
            {
                stream.shutdown().await;
                return Ok(false);
            }
            while let Some(event) = stream.recv().await {
                let event = event.map_err(anyhow::Error::msg)?;
                if matches!(event.payload, DaemonEventPayload::ResyncRequired) {
                    // The server sends this on every connection, and again
                    // after lag. Resync the projection on the same reader.
                    let bootstrap = client.bootstrap().await?;
                    let snapshot = client.session(&session).await?;
                    if tx
                        .send(SessionDelivery {
                            generation,
                            update: SessionUpdate::Loaded(bootstrap, snapshot),
                        })
                        .await
                        .is_err()
                    {
                        stream.shutdown().await;
                        return Ok(false);
                    }
                    continue;
                }
                if tx
                    .send(SessionDelivery {
                        generation,
                        update: SessionUpdate::Event(event.payload),
                    })
                    .await
                    .is_err()
                {
                    stream.shutdown().await;
                    return Ok(false);
                }
            }
            stream.shutdown().await;
            anyhow::bail!("Connection interrupted. Reconnecting…")
        }
        .await;
        match result {
            Ok(false) => return,
            Err(error) => {
                if tx
                    .send(SessionDelivery {
                        generation,
                        update: SessionUpdate::Disconnected(error.to_string()),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

impl ChatSnapshot {
    pub fn receive(&mut self, delivery: SessionDelivery) -> bool {
        if delivery.generation != self.generation {
            return false;
        }
        match delivery.update {
            SessionUpdate::Loaded(bootstrap, session) => {
                if session.session_id != self.session_id {
                    return false;
                }
                self.harness.draft = None;
                self.conversation = Arc::new(session.conversations);
                self.working_context = Default::default();
                self.context_history = Default::default();
                self.sessions = Arc::new(bootstrap.sessions);
                self.tasks = Arc::new(bootstrap.tasks);
                self.sub_agents = Arc::new(bootstrap.sub_agents);
                self.providers = Arc::new(bootstrap.providers);
                self.models = Arc::new(bootstrap.models);
                self.tools = Arc::new(session.tools.into_iter().map(|t| t.name).collect());
                self.skills = Arc::new(bootstrap.skills);
                self.active_model = bootstrap
                    .chat_route
                    .map(|r| format!("{}/{}", r.provider, r.model));
                self.connected = true;
                self.error = None;
            }
            SessionUpdate::Event(DaemonEventPayload::Conversation(event)) => {
                if event.session_id() != self.session_id {
                    return false;
                }
                let turns = Arc::make_mut(&mut self.conversation);
                if let Some(turn) = turns.iter_mut().find(|t| t.run_id == event.run_id()) {
                    // A buffered start must not replace a newer paged snapshot.
                    if matches!(event, ConversationEvent::TurnStarted { .. }) {
                        return false;
                    }
                    let mut projection = ConversationProjection::new(turn.clone());
                    if !projection.apply(&event) {
                        return false;
                    }
                    *turn = projection.turn().clone();
                    if let ConversationEvent::TurnCompleted { usage, .. } = &event {
                        self.usage = usage.clone();
                        self.working_context = Default::default();
                        self.context_history = Default::default();
                    }
                } else if let ConversationEvent::TurnStarted { turn, .. } = event {
                    turns.push(turn);
                    self.usage = None;
                    self.working_context = Default::default();
                    self.context_history = Default::default();
                } else {
                    return false;
                }
            }
            SessionUpdate::Event(DaemonEventPayload::HarnessChanged(view)) => {
                self.harness = view;
                return true;
            }
            SessionUpdate::Event(DaemonEventPayload::Task(event)) => {
                let tasks = Arc::make_mut(&mut self.tasks);
                use crate::runtime::task_broker::TaskEvent;
                match event {
                    TaskEvent::Started(task) => {
                        if let Some(old) = tasks.iter_mut().find(|t| t.id == task.id) {
                            *old = task;
                        } else {
                            tasks.push(task);
                        }
                    }
                    TaskEvent::Progress { id, message } => {
                        if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                            t.progress = Some(message);
                        }
                    }
                    TaskEvent::Finished { id, status, error } => {
                        if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                            t.status = status;
                            t.error = error;
                        }
                    }
                }
                if tasks.len() > 32 {
                    tasks.remove(0);
                }
            }
            SessionUpdate::Event(DaemonEventPayload::SubAgent(event)) => {
                let agents = Arc::make_mut(&mut self.sub_agents);
                use crate::agent::subagent::SubAgentEvent;
                match event {
                    SubAgentEvent::Registered(agent) => {
                        if let Some(old) = agents.iter_mut().find(|t| t.id == agent.id) {
                            *old = agent;
                        } else {
                            agents.push(agent);
                        }
                    }
                    SubAgentEvent::Status { id, status } => {
                        if let Some(a) = agents.iter_mut().find(|a| a.id == id) {
                            a.status = status;
                        }
                    }
                    SubAgentEvent::Text { id, delta } => {
                        if let Some(a) = agents.iter_mut().find(|a| a.id == id) {
                            let text = a.last_text.get_or_insert_default();
                            text.push_str(&delta);
                            if text.len() > 16384 {
                                let mut start = text.len() - 16384;
                                while !text.is_char_boundary(start) {
                                    start += 1;
                                }
                                *text = text[start..].into();
                            }
                        }
                    }
                    SubAgentEvent::Finished { id, status, error } => {
                        if let Some(a) = agents.iter_mut().find(|a| a.id == id) {
                            a.status = status;
                            a.error = error;
                        }
                    }
                }
                if agents.len() > 32 {
                    agents.remove(0);
                }
            }
            SessionUpdate::Event(
                DaemonEventPayload::ResyncRequired
                | DaemonEventPayload::WorkChanged(_)
                | DaemonEventPayload::ProjectsChanged(_)
                | DaemonEventPayload::SessionsChanged(_),
            ) => {}
            SessionUpdate::Disconnected(error) => {
                self.connected = false;
                self.error = Some(error);
            }
        }
        self.rebuild();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_session_results_and_older_revisions_do_not_replace_the_current_projection() {
        let mut snapshot = ChatSnapshot {
            session_id: "current".into(),
            generation: 3,
            ..Default::default()
        };
        let mut turn = ConversationTurnRecord::new(
            "current",
            "run",
            crate::runtime::run::RunKind::Chat,
            "original",
        );
        turn.items[0].content = ConversationItemContent::AssistantMessage {
            text: "latest".into(),
        };
        turn.items[0].revision = 4;
        let started = ConversationEvent::TurnStarted {
            session_id: "current".into(),
            run_id: "run".into(),
            turn: turn.clone(),
        };
        assert!(!snapshot.receive(SessionDelivery {
            generation: 2,
            update: SessionUpdate::Event(DaemonEventPayload::Conversation(started.clone()))
        }));
        assert!(snapshot.conversation.is_empty());
        assert!(snapshot.receive(SessionDelivery {
            generation: 3,
            update: SessionUpdate::Event(DaemonEventPayload::Conversation(started))
        }));
        let mut old = turn.items[0].clone();
        old.revision = 2;
        old.content = ConversationItemContent::AssistantMessage { text: "old".into() };
        let delayed = ConversationEvent::ItemCompleted {
            session_id: "current".into(),
            run_id: "run".into(),
            item: old,
        };
        assert!(!snapshot.receive(SessionDelivery {
            generation: 3,
            update: SessionUpdate::Event(DaemonEventPayload::Conversation(delayed))
        }));
        assert_eq!(snapshot.conversation[0], turn);
    }
}
