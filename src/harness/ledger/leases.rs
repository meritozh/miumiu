//! An open intent owns its session and, where applicable, its checkout. The
//! revision guard makes the conflict scan and acquisition one MMDB operation.
//! Reconciliation retains the original lease even after a daemon restart.
use super::*;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
#[error("{reason}: conflicting attempt {owner:?}")]
pub struct LeaseConflict {
    pub owner: AttemptKey,
    pub reason: &'static str,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Lease {
    pub key: AttemptKey,
    session_id: String,
    read_only: bool,
    workspace: Option<Workspace>,
}

#[derive(Serialize, Deserialize)]
struct Workspace {
    path: PathBuf,
    // Canonical names alone can miss a renamed directory or case-insensitive
    // aliases. Compare the captured object and its ancestors where available.
    #[cfg(unix)]
    lineage: Vec<(u64, u64)>,
}

impl Workspace {
    fn capture(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("workspace unavailable at dispatch")?;
        ensure!(path.is_dir(), "workspace is not a directory");
        #[cfg(unix)]
        let lineage = {
            use std::os::unix::fs::MetadataExt;
            path.ancestors()
                .map(|p| {
                    let stat = std::fs::metadata(p)?;
                    Ok::<_, std::io::Error>((stat.dev(), stat.ino()))
                })
                .collect::<std::io::Result<Vec<_>>>()?
        };
        Ok(Self {
            path,
            #[cfg(unix)]
            lineage,
        })
    }

    fn overlaps(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if self
            .lineage
            .first()
            .is_some_and(|id| other.lineage.contains(id))
            || other
                .lineage
                .first()
                .is_some_and(|id| self.lineage.contains(id))
        {
            return true;
        }
        self.path.starts_with(&other.path) || other.path.starts_with(&self.path)
    }
}

const GATE: &str = "meta/lease_revision";

pub(super) fn acquire(tx: &mut Transaction<'_>, key: &AttemptKey, scope: &Value) -> Result<()> {
    let parent = super::child::guard(tx, scope)?;
    let next = Lease {
        key: key.clone(),
        session_id: tx.run.session_id.clone(),
        read_only: scope
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        workspace: scope
            .get("workspace")
            .and_then(Value::as_str)
            .map(Path::new)
            .map(Workspace::capture)
            .transpose()?,
    };
    let revision = tx.ledger.state.get(NS, GATE)?.map_or(0, |r| r.revision);
    let mut after = None;
    loop {
        let page = tx
            .ledger
            .state
            .scan_page_after(NS, "open/", after.as_deref(), 32, 128)?;
        for item in page.entries {
            let active: Lease = serde_json::from_value(item.value)?;
            // The child only reads immutable Git objects through the parent's
            // pinned grant. It cannot touch the parent's working tree.
            if parent.as_ref() == Some(&active.key) {
                continue;
            }
            if tx.run.current.as_ref().is_some_and(|a| {
                a.key == active.key && a.phase.is_terminal() && a.handoff.is_some()
            }) {
                tx.writes.push(NamespacedStateMutation::new(
                    NS,
                    StateMutation::Delete {
                        key: item.key,
                        expected_revision: Some(item.revision),
                    },
                ));
                continue;
            }
            let reason = if active.session_id == next.session_id {
                Some("session_busy")
            } else if (!next.read_only || !active.read_only)
                && next
                    .workspace
                    .as_ref()
                    .zip(active.workspace.as_ref())
                    .is_some_and(|(a, b)| a.overlaps(b))
            {
                Some("workspace_busy")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(LeaseConflict {
                    owner: active.key,
                    reason,
                }
                .into());
            }
        }
        after = page.next_after;
        if after.is_none() {
            break;
        }
    }
    tx.writes.push(put(GATE.into(), &Value::Null, revision)?);
    tx.writes
        .push(put(format!("open/{}", key.attempt_id), &next, 0)?);
    Ok(())
}

pub(super) fn release(tx: &mut Transaction<'_>, key: &AttemptKey) -> Result<()> {
    let open = format!("open/{}", key.attempt_id);
    let row = tx
        .ledger
        .state
        .get(NS, &open)?
        .context("open attempt index missing")?;
    tx.writes.push(NamespacedStateMutation::new(
        NS,
        StateMutation::Delete {
            key: open.into_bytes(),
            expected_revision: Some(row.revision),
        },
    ));
    Ok(())
}
