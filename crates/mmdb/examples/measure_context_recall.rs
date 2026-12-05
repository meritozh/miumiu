//! Seed from local Markdown task artifacts, then compare small and ample lexical budgets.
//! Each level-two Markdown section becomes a note backed by its complete source document.
use anyhow::{ensure, Result};
use mmdb::context::*;
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope, TemporalFacts};
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let root = PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("provide mode and database path"))?,
    );
    let db = match mode.as_str() {
        "seed" => MemoryDatabase::create_context(root)?,
        "query" => MemoryDatabase::open_context(root)?,
        _ => anyhow::bail!("seed PATH DOCUMENTS... or query PATH QUERIES..."),
    };
    let store = db.context(ContextAccess::new("public-corpus", Actor::System))?;
    if mode == "seed" {
        let ty = store
            .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))?
            .pin;
        let mut sections = 0;
        for arg in args {
            let path = PathBuf::from(arg);
            let name = path.file_name().unwrap().to_str().unwrap();
            let raw = std::fs::read_to_string(&path)?;
            let source = store
                .append_history(
                    OperationId::new(),
                    HistoryInput {
                        session: "corpus".into(),
                        event_id: name.into(),
                        scope: Scope::Personal,
                        sources: vec![],
                        kind: HistoryKind::UserMessage,
                        occurred_at_ms: 1,
                        expected_sequence: None,
                        media_type: "text/markdown".into(),
                    },
                    raw.as_bytes(),
                )?
                .pin;
            for (i, section) in raw.split("\n## ").enumerate() {
                if section.trim().is_empty() {
                    continue;
                }
                store.save_object(
                    OperationId::new(),
                    ObjectInput {
                        type_pin: ty.clone(),
                        scope: Scope::Personal,
                        properties: BTreeMap::from([
                            ("title".into(), json!(format!("{name}#{i}"))),
                            ("text".into(), json!(section)),
                        ]),
                        sources: vec![source.clone()],
                        information: InformationKind::Inference,
                        temporal: TemporalFacts::observed_at(1),
                    },
                )?;
                sections += 1;
            }
        }
        println!("seeded {sections} sections");
    } else {
        for text in args {
            for limit in [8, 4096] {
                let found = store.recall(ContextQuery {
                    text: text.clone(),
                    seeds: Vec::new(),
                    valid_at_ms: None,
                    budget: RecallBudget {
                        max_candidates: limit,
                        max_depth: 0,
                        max_edges: 0,
                        max_results: 3,
                    },
                })?;
                let mut hits = Vec::new();
                for hit in found.hits {
                    let RecordBody::Object(properties) = hit.record.body else {
                        anyhow::bail!("non-note hit")
                    };
                    hits.push(json!({"pin":hit.record.header.pin,"section":properties["title"]}));
                }
                ensure!(!hits.is_empty(), "no hits for {text:?}");
                println!("{}", json!({"query":text,"budget":limit,"hits":hits}));
            }
        }
    }
    Ok(())
}
