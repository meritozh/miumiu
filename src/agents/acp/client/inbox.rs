//! One ordered queue for synchronous ACP callbacks. Reserving slots in the
//! same FIFO keeps permissions behind the updates they depend on.
use super::{v2, Inbound};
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
    pub(super) fn send(&self, frame: Inbound) {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed || queue.lost {
            drop(queue);
            frame.before_prompt();
            return;
        }
        let limit = match &frame {
            Inbound::Permission(..)
            | Inbound::Update(v2::UpdateSessionNotification {
                update: v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(_)),
                ..
            }) => UPDATES + CONTROL,
            Inbound::Update(update) => {
                if queue.frames.len() >= UPDATES / 2 && coalesce(queue.frames.back_mut(), update) {
                    return;
                }
                UPDATES
            }
        };
        if queue.frames.len() >= limit {
            queue.lost = true;
            drop(queue);
            frame.before_prompt();
        } else {
            queue.frames.push_back(frame);
        }
        self.ready.notify_one();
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
}
