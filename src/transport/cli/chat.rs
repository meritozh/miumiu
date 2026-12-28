//! A chat turn is one submission followed by a read-only subscription.
//! Decisions are explicit inbox commands, never lines typed ahead on stdin.
use anyhow::{ensure, Context, Result};
use futures::StreamExt;
use miumiu_client::{
    Client, Content, Entry, HistoryQuery, Input, InputPart, ModelItem, Open, Outcome, Receipt,
    SessionFrame, TurnState, WhenBusy,
};
use std::io::{self, IsTerminal, Write};
use tokio::io::{AsyncBufReadExt, BufReader};
use uuid::Uuid;

pub async fn run_chat(
    client: &Client,
    session: Option<Uuid>,
    message: Option<String>,
) -> Result<()> {
    let session = match session {
        Some(id) => id,
        None => client.open(&Open::default()).await?,
    };
    eprintln!("miumiu chat — session {session}");
    if let Some(text) = message {
        return submit(client, session, text).await;
    }

    eprintln!("Type /quit to exit. Use `miumiu inbox` in another terminal for decisions.");
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    loop {
        if io::stdin().is_terminal() {
            eprint!("you> ");
        }
        let line = tokio::select! {
            line = stdin.next_line() => line?,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                // An uncancellable stdin read would otherwise hold runtime shutdown.
                std::process::exit(130);
            }
        };
        let Some(line) = line else { return Ok(()) };
        match line.trim() {
            "" => continue,
            "/quit" | "/exit" => return Ok(()),
            text => submit(client, session, text.to_owned()).await?,
        }
    }
}

async fn submit(client: &Client, session: Uuid, text: String) -> Result<()> {
    let receipt_id = Uuid::new_v4();
    let input = Input {
        receipt_id,
        parts: vec![InputPart::Text { text }],
        reply_to: None,
        when_busy: WhenBusy::Reject,
        self_contained: false,
    };
    let Receipt::Accepted { seq } = client.input(session, &input).await? else {
        anyhow::bail!("expected immediate acceptance for receipt {receipt_id}");
    };
    let mut output = TurnOutput {
        receipt_id,
        next: seq,
        turn: None,
    };
    let mut watch = client.watch(session, None);
    let mut inbox = client.inbox(None);
    let mut stopping = false;
    loop {
        tokio::select! {
            frame = watch.next() => {
                let frame = frame.context("session watch closed before turn end")??;
                if let Some(end) = output.frame(client, session, frame).await? {
                    return finish(end);
                }
            }
            update = inbox.next() => {
                let gates = update.context("inbox closed")??.data.gates;
                for gate in gates.into_iter().filter(|g| !g.closed && g.root == session) {
                    eprintln!("Gate {} awaits a decision. Run `miumiu inbox` in another terminal.", gate.id);
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal?;
                if stopping {
                    std::process::exit(130);
                }
                stopping = true;
                eprintln!("Stopping the turn. Press Ctrl-C again to detach.");
                tokio::select! {
                    result = output.stop(client, session) => result?,
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        std::process::exit(130);
                    }
                }
            }
        }
    }
}

fn finish(end: Outcome) -> Result<()> {
    println!();
    match end {
        Outcome::Completed => Ok(()),
        Outcome::Cancelled => std::process::exit(130),
        Outcome::Failed(reason) | Outcome::Faulted(reason) => {
            anyhow::bail!("turn failed: {reason:?}")
        }
        Outcome::Interrupted => anyhow::bail!("turn interrupted"),
    }
}

struct TurnOutput {
    receipt_id: Uuid,
    next: u64,
    turn: Option<u64>,
}

impl TurnOutput {
    // A disconnected watch may lag behind a later turn from another client.
    // Stop is session-scoped, so check the current turn before asking.
    async fn stop(&self, client: &Client, session: Uuid) -> Result<()> {
        let turn = match self.turn {
            Some(turn) => turn,
            None => {
                let history = client
                    .history(
                        session,
                        &HistoryQuery {
                            before: Some(self.next + 1),
                            limit: Some(1),
                        },
                    )
                    .await?;
                let entry = history.entries.first().context("missing input")?;
                self.input_turn(entry)?
            }
        };
        let current = client.session(session).await?;
        if current.last_turn == turn && matches!(current.state, Some(TurnState::Running)) {
            client.stop(session).await?;
        }
        Ok(())
    }

    fn input_turn(&self, entry: &Entry) -> Result<u64> {
        ensure!(
            matches!(entry.content, Content::Input {receipt_id, ..} if receipt_id == self.receipt_id),
            "session history disagrees with the input receipt"
        );
        Ok(entry.turn)
    }

    async fn frame(
        &mut self,
        client: &Client,
        session: Uuid,
        frame: SessionFrame,
    ) -> Result<Option<Outcome>> {
        // A replacement snapshot is a suffix. Recover only missing entries
        // in bounded forward slices, even after a long disconnect.
        if let Some(first) = frame.data.entries.first() {
            while self.next < first.seq {
                let count = (first.seq - self.next).min(64);
                let page = client
                    .history(
                        session,
                        &HistoryQuery {
                            before: Some(self.next + count),
                            limit: Some(count as usize),
                        },
                    )
                    .await?;
                ensure!(
                    page.entries.len() == count as usize,
                    "turn history no longer available"
                );
                if let Some(end) = self.entries(page.entries, &mut io::stdout())? {
                    return Ok(Some(end));
                }
            }
        }
        if io::stderr().is_terminal() {
            eprint!("\x1b[K");
        }
        let end = self.entries(frame.data.entries, &mut io::stdout())?;
        if let Some(draft) = frame
            .data
            .draft
            .filter(|d| Some(d.turn) == self.turn && end.is_none() && io::stderr().is_terminal())
        {
            let line: String = draft
                .text
                .chars()
                .filter(|c| !c.is_control())
                .rev()
                .take(48)
                .collect();
            // Save the cursor so the next preview or commit overwrites
            // only this preview and never erases earlier committed output.
            eprint!("\x1b7{}\x1b8", line.chars().rev().collect::<String>());
        }
        Ok(end)
    }

    fn entries(&mut self, entries: Vec<Entry>, out: &mut impl Write) -> Result<Option<Outcome>> {
        for entry in entries {
            if entry.seq < self.next {
                continue;
            }
            ensure!(
                entry.seq == self.next,
                "session watch skipped entry {}",
                self.next
            );
            self.next += 1;
            if self.turn.is_none() {
                self.turn = Some(self.input_turn(&entry)?);
                continue;
            }
            ensure!(self.turn == Some(entry.turn), "missing turn end");
            match entry.content {
                Content::Model { items, .. } => write_text(out, items)?,
                Content::TurnEnd { outcome, .. } => return Ok(Some(outcome)),
                _ => {}
            }
        }
        Ok(None)
    }
}

fn write_text(out: &mut impl Write, items: Vec<ModelItem>) -> Result<()> {
    for item in items {
        if let ModelItem::Text { text } = item {
            let safe: String = text
                .chars()
                .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
                .collect();
            out.write_all(safe.as_bytes())?;
        }
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_client::Usage;

    fn entry(seq: u64, turn: u64, content: Content) -> Entry {
        Entry {
            seq,
            turn,
            content,
            at_ms: 0,
        }
    }

    fn model(text: &str) -> Content {
        Content::Model {
            step: 1,
            items: vec![ModelItem::Text {
                text: text.to_owned(),
            }],
            usage: Usage::default(),
        }
    }

    #[test]
    fn a_replacement_snapshot_never_reprints_text_or_follows_another_turn() {
        let receipt_id = Uuid::new_v4();
        let mut output = TurnOutput {
            receipt_id,
            next: 4,
            turn: None,
        };
        let mut text = Vec::new();
        let mut log = vec![
            entry(3, 1, model("earlier")),
            entry(
                4,
                2,
                Content::Input {
                    receipt_id,
                    author: miumiu_client::Author::Owner,
                    parts: vec![],
                },
            ),
            entry(5, 2, model("accepted")),
        ];
        assert_eq!(output.entries(log.clone(), &mut text).unwrap(), None);
        log.push(entry(
            6,
            2,
            Content::TurnEnd {
                outcome: Outcome::Completed,
                usage: Usage::default(),
            },
        ));
        log.push(entry(7, 3, model("later")));
        assert_eq!(
            output.entries(log, &mut text).unwrap(),
            Some(Outcome::Completed)
        );
        assert_eq!(text, b"accepted");
    }

    #[test]
    fn an_unrelated_receipt_cannot_supply_the_answer() {
        let mut output = TurnOutput {
            receipt_id: Uuid::new_v4(),
            next: 1,
            turn: None,
        };
        let input = Content::Input {
            receipt_id: Uuid::new_v4(),
            author: miumiu_client::Author::Owner,
            parts: vec![],
        };
        assert!(output
            .entries(vec![entry(1, 1, input)], &mut Vec::new())
            .is_err());
    }
}
