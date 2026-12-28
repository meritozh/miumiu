//! External prompts have their own positive disclosure list. The caller
//! supplies a visible window and audience-specific export pins. No prompt
//! head, private reasoning, recall or raw tool result is an export source.
use crate::{
    entry::{Author, Entry, Part, Record},
    permission::EffectiveMode,
    session::{BlobRef, Seq},
};
use serde::Serialize;
use std::path::Path;

// Same conservative framing as estimate_window_tokens, for one ACP message.
pub const MAX_TOKENS: usize = 2048;
pub const MAX_BYTES: usize = crate::budget::message_bytes(MAX_TOKENS);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Purpose {
    Task,
    Excerpt,
    StandingOrders,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourcePin {
    pub source: String,
    pub purpose: Purpose,
    pub content: BlobRef,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Export<'a> {
    pub pin: &'a SourcePin,
    pub text: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub enum Goal<'a> {
    /// Verbatim latest Owner input.
    Owner,
    /// Prose delegated by an agent requires an explicit export grant.
    Delegated(Export<'a>),
}

#[derive(Debug, Serialize)]
pub struct Bounds<'a> {
    pub cwd: &'a Path,
    pub mode: EffectiveMode,
    pub forbidden: &'a [String],
}

#[derive(Debug)]
pub struct Brief<'a> {
    pub goal: Goal<'a>,
    pub output_contract: &'a str,
    pub bounds: Bounds<'a>,
    pub grants: &'a [SourcePin],
    pub excerpts: &'a [Export<'a>],
    /// Zero unless history disclosure was authorized.
    pub max_owner_quotes: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Disclosure {
    pub prompt: String,
    /// Persist this cursor only after successful delivery.
    pub through: Seq,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DisclosureError {
    #[error("missing Owner input or output contract")]
    MissingInput,
    #[error("external prompts require text-only Owner input")]
    Media,
    #[error("export does not match its authorized source")]
    Unauthorized,
    #[error("external prompt exceeds the token budget")]
    TooLarge,
    #[error("external prompt is not valid JSON text")]
    Encoding,
}

#[derive(Serialize)]
struct Quote<'a> {
    seq: Seq,
    text: Vec<&'a str>,
}

fn owner(record: &Record) -> Option<Result<Quote<'_>, DisclosureError>> {
    let Entry::Input {
        author: Author::Owner,
        parts,
        ..
    } = &record.entry
    else {
        return None;
    };
    let text = parts
        .iter()
        .map(|p| match p {
            Part::Text(text) => Ok(text.as_str()),
            Part::Media { .. } => Err(DisclosureError::Media),
        })
        .collect::<Result<Vec<_>, _>>();
    Some(text.and_then(|text| {
        if text.iter().all(|s| s.trim().is_empty()) {
            return Err(DisclosureError::MissingInput);
        }
        Ok(Quote {
            seq: record.seq,
            text,
        })
    }))
}

fn authorized(export: Export<'_>, grants: &[SourcePin]) -> bool {
    !export.pin.source.trim().is_empty()
        && !export.text.trim().is_empty()
        && grants.contains(export.pin)
        && BlobRef::of(export.text.as_bytes()) == export.pin.content
}

#[derive(Serialize)]
#[serde(untagged)]
enum Task<'a> {
    Owner(Quote<'a>),
    Delegated(Export<'a>),
}

#[derive(Serialize)]
struct Package<'a> {
    goal: Task<'a>,
    output_contract: &'a str,
    bounds: Bounds<'a>,
    excerpts: Vec<Export<'a>>,
    owner_quotes: Vec<Quote<'a>>,
}

fn encode(value: &impl Serialize) -> Result<String, DisclosureError> {
    // Limit the encoded bytes, including JSON escapes, before allocating
    // a potentially unbounded string.
    let mut bytes = [0; MAX_BYTES];
    let mut remaining = &mut bytes[..];
    serde_json::to_writer(&mut remaining, value).map_err(|err| {
        if err.is_io() {
            DisclosureError::TooLarge
        } else {
            DisclosureError::Encoding
        }
    })?;
    let used = MAX_BYTES - remaining.len();
    String::from_utf8(bytes[..used].to_vec()).map_err(|_| DisclosureError::Encoding)
}

/// Required fields are never truncated. Keep the most recent whole quotes
/// that fit, in their original chronological order.
pub fn brief(spec: Brief<'_>, visible: &[Record]) -> Result<Disclosure, DisclosureError> {
    if spec.output_contract.trim().is_empty() {
        return Err(DisclosureError::MissingInput);
    }
    let mut owners = visible.iter().rev().filter_map(owner);
    let goal = match spec.goal {
        Goal::Owner => Task::Owner(owners.next().ok_or(DisclosureError::MissingInput)??),
        Goal::Delegated(export)
            if export.pin.purpose == Purpose::Task && authorized(export, spec.grants) =>
        {
            Task::Delegated(export)
        }
        Goal::Delegated(_) => return Err(DisclosureError::Unauthorized),
    };
    let excerpts = spec
        .excerpts
        .iter()
        .copied()
        .filter(|e| e.pin.purpose != Purpose::Task && authorized(*e, spec.grants))
        .collect();
    let mut package = Package {
        goal,
        output_contract: spec.output_contract,
        bounds: spec.bounds,
        excerpts,
        owner_quotes: vec![],
    };
    let mut prompt = encode(&package)?;
    for quote in owners.take(spec.max_owner_quotes) {
        package.owner_quotes.insert(0, quote?);
        match encode(&package) {
            Ok(next) => prompt = next,
            Err(DisclosureError::TooLarge) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(Disclosure {
        prompt,
        through: visible.last().map_or(0, |r| r.seq),
    })
}

/// A resume never rebuilds history. Do not silently skip a large Owner
/// message or advance the cursor on failure.
pub fn delta(visible: &[Record], after: Seq) -> Result<Disclosure, DisclosureError> {
    let mut owners = Vec::new();
    for quote in visible.iter().filter(|r| r.seq > after).filter_map(owner) {
        owners.push(quote?);
        if owners.len() > MAX_BYTES / 2 {
            return Err(DisclosureError::TooLarge);
        }
    }
    let through = owners.last().ok_or(DisclosureError::MissingInput)?.seq;
    Ok(Disclosure {
        prompt: encode(&owners)?,
        through,
    })
}

#[cfg(test)]
mod tests;
