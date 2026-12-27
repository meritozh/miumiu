//! One ordered queue for synchronous ACP callbacks. Reserving slots in the
//! same FIFO keeps permissions behind the updates they depend on.
use super::{calls, v2, Inbound};
use crate::agents::acp::spec::UsageReader;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

const UPDATES: usize = 128;
const CONTROL: usize = 8;

#[derive(Debug, thiserror::Error)]
#[error("ACP inbox overflow: cannot establish the agent's final mode or effects")]
pub(in crate::agents::acp) struct LostUpdate;

#[derive(Default)]
struct Queue {
    frames: VecDeque<Inbound>,
    usage_reader: Option<(UsageReader, bool)>,
    lost: bool,
    closed: bool,
}

#[derive(Default)]
pub(super) struct Sender {
    queue: Mutex<Queue>,
    ready: Notify,
}

pub(in crate::agents::acp) struct Inbox(Arc<Sender>);

pub(super) fn channel() -> (Arc<Sender>, Inbox) {
    let send = Arc::new(Sender::default());
    (send.clone(), Inbox(send))
}

impl Sender {
    pub(super) fn send(&self, mut frame: Inbound) {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed || queue.lost {
            drop(queue);
            frame.before_prompt();
            return;
        }
        let limit = match &mut frame {
            Inbound::Permission(..)
            | Inbound::Update(v2::UpdateSessionNotification {
                update: v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(_)),
                ..
            }) => UPDATES + CONTROL,
            Inbound::Update(update) => {
                if queue.absorb(update) {
                    return;
                }
                UPDATES
            }
        };
        if queue.at_capacity(limit, &frame) {
            queue.lost = true;
            drop(queue);
            frame.before_prompt();
        } else {
            queue.frames.push_back(frame);
        }
        self.ready.notify_one();
    }
}

impl Queue {
    // One extra snapshot slot keeps usage from displacing an update
    // or taking any of the reserved permission capacity.
    fn at_capacity(&self, limit: usize, frame: &Inbound) -> bool {
        let usage = |item: &Inbound| {
            matches!(
                item,
                Inbound::Update(v2::UpdateSessionNotification {
                    update: v2::SessionUpdate::UsageUpdate(_),
                    ..
                })
            )
        };
        if self.frames.len() < limit {
            return false;
        }
        if self.frames.iter().any(usage) {
            return self.frames.len() > limit;
        }
        !usage(frame)
    }

    // Project away only data that the turn never consumes. All permission,
    // mode, tool-state and terminal frames keep their original FIFO order.
    fn absorb(&mut self, next: &mut v2::UpdateSessionNotification) -> bool {
        use v2::SessionUpdate::*;
        match &mut next.update {
            AgentThoughtChunk(_)
            | AgentThought(_)
            | ToolCallContentChunk(_)
            | TerminalOutputChunk(_) => true,
            ToolCallUpdate(patch) => calls::output_only(patch),
            UsageUpdate(patch) => self.merge_usage(&next.session_id, patch),
            _ => self.frames.len() >= UPDATES / 2 && coalesce(self.frames.back_mut(), next),
        }
    }

    // Usage is a snapshot delivered in patches. A missing field preserves
    // the earlier value, including a provider's last valid spend. Never
    // combine two sessions or carry a later patch back across Idle.
    fn merge_usage(&mut self, id: &v2::SessionId, patch: &mut v2::UsageUpdate) -> bool {
        use v2::SessionUpdate::{StateUpdate, UsageUpdate};
        for frame in self.frames.iter_mut().rev() {
            let Inbound::Update(prior) = frame else {
                continue;
            };
            if prior.session_id != *id {
                continue;
            }
            if matches!(prior.update, StateUpdate(v2::StateUpdate::Idle(_))) {
                break;
            }
            let UsageUpdate(current) = &mut prior.update else {
                continue;
            };
            if !patch.used.is_undefined() {
                current.used = std::mem::take(&mut patch.used);
            }
            if !patch.size.is_undefined() {
                current.size = std::mem::take(&mut patch.size);
            }
            let spend = self
                .usage_reader
                .and_then(|(read, resumed)| read(patch.meta.value()?, resumed));
            if spend.is_some() {
                current.meta = std::mem::take(&mut patch.meta);
            }
            return true;
        }
        false
    }
}

// Only consecutive text chunks of one message are additive. A replacement,
// another message or a permission is an ordering barrier.
fn coalesce(last: Option<&mut Inbound>, next: &v2::UpdateSessionNotification) -> bool {
    let Some(Inbound::Update(last)) = last else {
        return false;
    };
    if last.session_id != next.session_id {
        return false;
    }
    use v2::{ContentBlock::Text, SessionUpdate::AgentMessageChunk as Chunk};
    let (Chunk(a), Chunk(b)) = (&mut last.update, &next.update) else {
        return false;
    };
    let (Text(left), Text(right)) = (&mut a.content, &b.content) else {
        return false;
    };
    if a.message_id != b.message_id || left.text.len() + right.text.len() > 64 * 1024 {
        return false;
    }
    left.text.push_str(&right.text);
    true
}

impl Inbox {
    pub(in crate::agents::acp) fn track_usage(
        &mut self,
        reader: Option<UsageReader>,
        resumed: bool,
    ) {
        self.0.queue.lock().unwrap().usage_reader = reader.map(|read| (read, resumed));
    }

    pub(in crate::agents::acp) fn try_recv(&self) -> Result<Option<Inbound>, LostUpdate> {
        let mut q = self.0.queue.lock().unwrap();
        if q.lost {
            return Err(LostUpdate);
        }
        Ok(q.frames.pop_front())
    }

    pub(in crate::agents::acp) async fn recv(&self) -> Result<Inbound, LostUpdate> {
        loop {
            if let Some(frame) = self.try_recv()? {
                return Ok(frame);
            }
            self.0.ready.notified().await;
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        let mut q = self.0.queue.lock().unwrap();
        q.closed = true;
        let pending = std::mem::take(&mut q.frames);
        drop(q);
        for frame in pending {
            frame.before_prompt();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(message: String, text: &str) -> Inbound {
        Inbound::Update(v2::UpdateSessionNotification::new(
            "s",
            v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(
                v2::ContentBlock::Text(v2::TextContent::new(text)),
                message,
            )),
        ))
    }

    #[test]
    fn permission_control_has_reserved_space_behind_all_prior_updates() {
        let (sender, inbox) = channel();
        for i in 0..UPDATES {
            sender.send(chunk(i.to_string(), "a"));
        }
        sender.send(Inbound::Update(v2::UpdateSessionNotification::new(
            "s",
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(
                v2::RequiresActionStateUpdate::new(),
            )),
        )));
        for _ in 0..UPDATES {
            let Inbound::Update(frame) = inbox.try_recv().unwrap().unwrap() else {
                panic!()
            };
            assert!(matches!(
                frame.update,
                v2::SessionUpdate::AgentMessageChunk(_)
            ));
        }
        let Inbound::Update(frame) = inbox.try_recv().unwrap().unwrap() else {
            panic!()
        };
        assert!(matches!(frame.update, v2::SessionUpdate::StateUpdate(_)));
    }

    #[test]
    fn pressure_merges_only_adjacent_drafts_and_a_lost_update_poison_is_sticky() {
        let (sender, inbox) = channel();
        for i in 0..UPDATES {
            sender.send(chunk(i.to_string(), "a"));
        }
        sender.send(chunk((UPDATES - 1).to_string(), "b"));
        for _ in 1..UPDATES {
            inbox.try_recv().unwrap().unwrap();
        }
        let Inbound::Update(last) = inbox.try_recv().unwrap().unwrap() else {
            panic!()
        };
        let v2::SessionUpdate::AgentMessageChunk(last) = last.update else {
            panic!()
        };
        let v2::ContentBlock::Text(text) = last.content else {
            panic!()
        };
        assert_eq!(text.text, "ab");
        for i in 0..=UPDATES {
            sender.send(chunk(i.to_string(), "c"));
        }
        assert!(inbox.try_recv().is_err());
        assert!(inbox.try_recv().is_err());
    }

    #[test]
    fn stalled_consumer_keeps_the_latest_usage_and_every_semantic_update() {
        use v2::SessionUpdate::{AgentThoughtChunk, ToolCallUpdate, UsageUpdate};
        let (sender, inbox) = channel();
        let send = |update| {
            sender.send(Inbound::Update(v2::UpdateSessionNotification::new(
                "s", update,
            )))
        };
        send(ToolCallUpdate(
            v2::ToolCallUpdate::new("call").kind(v2::ToolKind::Execute),
        ));
        send(UsageUpdate(v2::UsageUpdate::new().size(8192)));
        // The consumer cannot drain while its activity sink is backpressured.
        for n in 1..=1024 {
            send(AgentThoughtChunk(v2::ContentChunk::new(
                v2::ContentBlock::Text(v2::TextContent::new("thinking")),
                "t",
            )));
            send(ToolCallUpdate(
                v2::ToolCallUpdate::new("call").raw_output(serde_json::json!(n)),
            ));
            send(UsageUpdate(v2::UsageUpdate::new().used(n)));
            if n == 512 {
                send(ToolCallUpdate(
                    v2::ToolCallUpdate::new("call").raw_input(serde_json::json!({"command": "ls"})),
                ));
            }
        }
        send(ToolCallUpdate(
            v2::ToolCallUpdate::new("call").status(v2::ToolCallStatus::Completed),
        ));
        let mut calls = Vec::new();
        let mut usage = Vec::new();
        while let Some(frame) = inbox.try_recv().unwrap() {
            let Inbound::Update(update) = frame else {
                panic!()
            };
            match update.update {
                ToolCallUpdate(call) => calls.push(call),
                UsageUpdate(patch) => usage.push((patch.used.take(), patch.size.take())),
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert_eq!(usage, [(Some(1024), Some(8192))]);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].kind.value(), Some(&v2::ToolKind::Execute));
        assert_eq!(
            calls[1].raw_input.value(),
            Some(&serde_json::json!({"command": "ls"}))
        );
        assert_eq!(
            calls[2].status.value(),
            Some(&v2::ToolCallStatus::Completed)
        );
    }

    #[test]
    fn usage_preserves_the_last_spend_and_respects_session_and_idle_boundaries() {
        use v2::SessionUpdate::{StateUpdate, UsageUpdate};
        let (sender, mut inbox) = channel();
        inbox.track_usage(
            Some(|meta, _| Some((meta.get("tokens")?.as_u64()?, 0))),
            false,
        );
        let send = |id, update| {
            sender.send(Inbound::Update(v2::UpdateSessionNotification::new(
                id, update,
            )))
        };
        let usage = |value| UsageUpdate(serde_json::from_value(value).unwrap());
        send(
            "a",
            usage(serde_json::json!({"used":1,"size":9,"_meta":{"tokens":2}})),
        );
        send("b", usage(serde_json::json!({"used":3})));
        send(
            "a",
            usage(serde_json::json!({"used":4,"_meta":{"tokens":5}})),
        );
        send(
            "a",
            usage(serde_json::json!({"size":null,"_meta":{"other":1}})),
        );
        send(
            "a",
            StateUpdate(v2::StateUpdate::Idle(v2::IdleStateUpdate::new())),
        );
        send("a", usage(serde_json::json!({"used":6})));
        let pop = || {
            let Inbound::Update(next) = inbox.try_recv().unwrap().unwrap() else {
                panic!()
            };
            next.update
        };
        let UsageUpdate(first) = pop() else { panic!() };
        assert_eq!(first.used.take(), Some(4));
        assert!(!first.size.is_undefined());
        assert_eq!(first.size.take(), None);
        assert_eq!(first.meta.value().unwrap()["tokens"], 5);
        assert_eq!(pop(), usage(serde_json::json!({"used":3})));
        assert!(matches!(pop(), StateUpdate(v2::StateUpdate::Idle(_))));
        assert_eq!(pop(), usage(serde_json::json!({"used":6})));
        assert!(inbox.try_recv().unwrap().is_none());
    }

    #[test]
    fn usage_cannot_displace_a_semantic_frame_at_capacity() {
        let (sender, inbox) = channel();
        for i in 0..UPDATES {
            sender.send(chunk(i.to_string(), "text"));
        }
        for _ in 0..CONTROL {
            sender.send(Inbound::Update(v2::UpdateSessionNotification::new(
                "s",
                v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(
                    v2::RequiresActionStateUpdate::new(),
                )),
            )));
        }
        for i in 0..1000 {
            sender.send(Inbound::Update(v2::UpdateSessionNotification::new(
                "s",
                v2::SessionUpdate::UsageUpdate(v2::UsageUpdate::new().used(i)),
            )));
        }
        for _ in 0..=UPDATES + CONTROL {
            assert!(inbox.try_recv().unwrap().is_some());
        }
        assert!(inbox.try_recv().unwrap().is_none());
    }
}
