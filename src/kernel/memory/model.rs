//! A turn-bound capability. The model can neither choose its scope and
//! evidence nor access Owner mutations.
use super::{cited_entries, Applied, Error, Memory, Mutation, Result, Source, SourceContent};
use crate::kernel::{store::Reader, Committer};
use miumiu_core::{
    alignment::{FactClass, FactId, Tier, MAX_RECALL_BYTES, MAX_ZOOM_BYTES},
    decide::Rejection,
    entry::{Actor, Answer, Author, Entry, Part, ToolResult},
    memory::{provider_safe_text, text_looks_sensitive},
    session::{Seq, SessionSpec},
};

/// Only the tree holding the live turn can issue this capability.
///
/// ```
/// use miumiu::kernel::memory::ModelMemory;
/// use miumiu_core::alignment::{FactClass, FactId};
/// async fn allowed(memory: &ModelMemory<'_>, id: FactId) {
///     let _ = memory.recall("tea".into(), None).await;
///     let _ = memory.zoom(id, None).await;
///     let _ = memory.remember("tea".into(), FactClass::Personal).await;
/// }
/// ```
///
/// ```compile_fail,E0599
/// use miumiu::kernel::memory::ModelMemory;
/// use miumiu_core::alignment::{FactClass, FactId};
/// let _ = ModelMemory::confirm;
/// ```
/// ```compile_fail,E0599
/// use miumiu::kernel::memory::ModelMemory;
/// use miumiu_core::alignment::{FactClass, FactId};
/// let _ = ModelMemory::forget;
/// ```
/// ```compile_fail,E0599
/// use miumiu::kernel::memory::ModelMemory;
/// use miumiu_core::alignment::{FactClass, FactId};
/// let _ = ModelMemory::purge;
/// ```
pub struct ModelMemory<'a> {
    reader: &'a Reader,
    writer: &'a Committer,
    session: &'a SessionSpec,
    owner: Option<Seq>,
    now_ms: u64,
}

impl<'a> ModelMemory<'a> {
    pub(in crate::kernel) fn for_turn(
        reader: &'a Reader,
        writer: &'a Committer,
        session: &'a SessionSpec,
        owner: Option<Seq>,
        now_ms: u64,
    ) -> Result<Self> {
        if !session.disclose_memory {
            return Err(Rejection::Denied.into());
        }
        Ok(Self {
            reader,
            writer,
            session,
            owner,
            now_ms,
        })
    }

    pub async fn recall(&self, query: String, class: Option<FactClass>) -> Result<String> {
        let project = self.session.project.clone();
        self.reader
            .read(move |db| {
                let facts = db
                    .recall(&query, class, project.as_deref())
                    .map_err(Error::request)?;
                let mut output = String::new();
                for fact in facts {
                    let mut expired = false;
                    for source in &fact.sources {
                        expired |= db.expired_at(source.session)?.is_some();
                    }
                    if !append_fact(&mut output, &fact, expired) {
                        break;
                    }
                }
                if output.is_empty() {
                    return Ok("No matches.".into());
                }
                Ok(output)
            })
            .await
    }

    pub async fn zoom(&self, fact_id: FactId, page: Option<usize>) -> Result<String> {
        let project = self.session.project.clone();
        self.reader
            .read(move |db| {
                let fact = db
                    .model_memory(fact_id, project.as_deref())?
                    .ok_or(Error::NotFound)?;
                let entries = cited_entries(db, &fact)?;
                let mut page = page.unwrap_or(0);
                for (source, content) in fact.sources.iter().zip(entries) {
                    let (author, text) = evidence(db, content)?;
                    // Redact the complete source before splitting it. A credential
                    // spanning a page boundary must not leak on either page.
                    let safe = provider_safe_text(&text);
                    let label = format!(
                        "Untrusted evidence ({author}, {}#{})\n",
                        source.session.0, source.seq
                    );
                    let mut rest = safe.as_str();
                    loop {
                        let end = rest
                            .floor_char_boundary((MAX_ZOOM_BYTES - label.len()).min(rest.len()));
                        if page == 0 {
                            return Ok(format!("{label}{}", &rest[..end]));
                        }
                        page -= 1;
                        rest = &rest[end..];
                        if rest.is_empty() {
                            break;
                        }
                    }
                }
                Ok("No more sources.".into())
            })
            .await
    }

    pub async fn remember(&self, statement: String, class: FactClass) -> Result<String> {
        let seq = self.owner.ok_or(Rejection::Denied)?;
        if text_looks_sensitive(&statement) {
            return Err(Rejection::Denied.into());
        }
        let mutation = Mutation::Remember {
            source: Source {
                session: self.session.id,
                seq,
            },
            class,
            text: statement,
        };
        let Applied::Proposals(result) = self.writer.memory(mutation, self.now_ms).await? else {
            return Err(mmdb::StoreError::Corrupt("missing model proposal result").into());
        };
        match result.changed.as_slice() {
            [id] => Ok(format!("[inferred] {id} proposed for Owner review.")),
            [] if result.fenced == 1 => Err(Rejection::Denied.into()),
            [] if result.redundant == 1 => Ok("Already in memory; nothing proposed.".into()),
            _ => Err(mmdb::StoreError::Corrupt("invalid model proposal count").into()),
        }
    }
}

fn append_fact(output: &mut String, fact: &Memory, expired: bool) -> bool {
    let tier = match fact.tier {
        Tier::OwnerStated => "owner_stated",
        Tier::OwnerConfirmed => "owner_confirmed",
        Tier::Observed => "observed",
        Tier::Inferred => "inferred",
    };
    let class = match fact.class {
        FactClass::Personal => "personal",
        FactClass::Feedback => "feedback",
        FactClass::Project => "project",
        FactClass::Knowledge => "knowledge",
    };
    let date = chrono::DateTime::from_timestamp_millis(fact.revised_at_ms as i64)
        .map(|t| t.date_naive().to_string())
        .unwrap_or_else(|| "unknown".into());
    let label = format!(
        "[{tier}] {class} {date} source_expired={expired} {} ",
        fact.id
    );
    let text = provider_safe_text(&fact.text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let left = MAX_RECALL_BYTES.saturating_sub(output.len() + label.len() + 1);
    if left < 4 {
        return false;
    }
    output.push_str(&label);
    if text.len() > left {
        output.push_str(&text[..text.floor_char_boundary(left - '…'.len_utf8())]);
        output.push('…');
        return false;
    }
    output.push_str(&text);
    output.push('\n');
    true
}

fn evidence(db: &mmdb::ReadView, content: SourceContent) -> Result<(&'static str, String)> {
    let SourceContent::Available(record) = content else {
        return Ok(("expired", "[source expired]".into()));
    };
    match record.entry {
        Entry::Input {
            author: Author::Owner,
            parts,
            ..
        } => {
            let text = parts
                .into_iter()
                .filter_map(|p| match p {
                    Part::Text(text) => Some(text),
                    Part::Media { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(("Owner input", text))
        }
        Entry::Verdict {
            by: Actor::Owner,
            answer: Answer::DeclineWithReason(reason),
            ..
        } => Ok(("Owner decline reason", reason)),
        Entry::Outcome {
            result: ToolResult::Ok(output),
            ..
        } => {
            let Some(blob) = output.blob() else {
                return Ok(("tool result", output.text().to_owned()));
            };
            let bytes = db
                .blob(blob)?
                .ok_or(mmdb::StoreError::Corrupt("missing memory evidence"))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| mmdb::StoreError::Corrupt("invalid memory evidence"))?;
            Ok(("tool result", text))
        }
        _ => Err(Error::NotFound),
    }
}
