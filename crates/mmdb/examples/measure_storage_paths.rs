//! Small reproducible process-level probes. Use an empty disposable directory for each writer.
//! Measure RSS externally, e.g. /usr/bin/time -l on macOS. Run seed first, then query in a new
//! process with its own copy of the seeded directory; no attempt is made to drop OS caches.
use anyhow::{ensure, Result};
use mmdb::{Database, NodeBuilder, DEFAULT_TENANT};
use mmdb_blob::BlobStore;
use mmdb_core::NodeKind;
use mmdb_query::{LogicalPlan, SortKey, SourceExecutor, Stats, TableId};
use std::{
    io::{self, Read},
    path::PathBuf,
    time::Instant,
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let path = PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("expected mode and directory"))?,
    );
    match mode.as_str() {
        "seed" => {
            ensure!(!path.exists(), "seed requires a new directory");
            let storage = mmdb_storage::Storage::open(path)?;
            for t in 0..256 {
                let mut node = NodeBuilder::new(NodeKind::Fact)
                    .text("sample ".repeat(4096))
                    .created_at(t)
                    .build();
                node.tenant = DEFAULT_TENANT;
                storage.put_node(&node)?;
            }
        }
        "query" => {
            ensure!(path.is_dir(), "seed the directory before measuring");
            let started = Instant::now();
            let db = Database::open(path)?;
            let opened = started.elapsed();
            let scan = LogicalPlan::Scan {
                table: TableId::Nodes,
                filter: None,
            };
            let exec = SourceExecutor::new(&db);
            let first = Instant::now();
            let mut cursor = exec.compile(&scan, 4)?;
            ensure!(cursor.next_batch()?.unwrap().rows.len() == 4);
            let first_batch = first.elapsed();
            drop(cursor);
            let plan = LogicalPlan::TopK {
                input: Box::new(scan),
                k: 4,
                by: SortKey::CreatedAtDesc,
            };
            let trace = exec.explain(&plan, &Stats::default(), 4)?;
            println!(
                "open_ms={:.1} first_batch_ms={:.2} top4_scan_rows={:?}",
                opened.as_secs_f64() * 1000.0,
                first_batch.as_secs_f64() * 1000.0,
                trace.children[0].actual_rows
            );
        }
        "blob" => {
            ensure!(!path.exists(), "blob probe requires a new directory");
            let store = BlobStore::open(path)?;
            const SIZE: u64 = 64 * 1024 * 1024;
            let hash = *store.put_stream(io::repeat(0x5a).take(SIZE))?.hash();
            let mut stream = store.get_stream(&hash)?;
            ensure!(io::copy(&mut stream, &mut io::sink())? == SIZE);
            println!("blob_bytes={SIZE}");
        }
        _ => anyhow::bail!("expected seed, query or blob"),
    }
    Ok(())
}
