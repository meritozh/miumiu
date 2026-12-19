#!/usr/bin/env bash
# Single-repository workspace verification with cached Cargo dependencies.
set -euo pipefail
export RUSTUP_AUTO_INSTALL=0
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

# The harness builds the same with or without Work: the task that owns a
# round reaches it only through the ports in src/harness/round.rs.
echo "=== harness boundary ==="
if grep -rn -- 'feature-work' src/harness; then
  echo "src/harness must not name feature-work; route Work through src/harness/round.rs" >&2
  exit 1
fi
# Nor does it name Work's types: what it keeps of a round has the owner's
# shape (OwnerReport) or its own (Spend, RoundMeter). The second and third
# patterns catch `work::` inside a grouped `use crate::{...}`.
if grep -rnE -- 'crate::work|crate::\{.*[^[:alnum:]_:]work::|^[[:space:]]*work::' src/harness; then
  echo "src/harness must not name crate::work; route Work through src/harness/round.rs" >&2
  exit 1
fi

suites=("$@")
if (( ${#suites[@]} == 0 )); then
  suites=(mmdb workspace minimal research)
fi

for suite in "${suites[@]}"; do
  case "$suite" in
    mmdb)
      echo "=== mmdb ==="
      cargo test --locked --offline -p mmdb
      ;;
    workspace)
      echo "=== workspace ==="
      cargo test --locked --offline --workspace
      ;;
    desktop)
      echo "=== desktop ==="
      cargo test --locked --offline --workspace --features desktop
      ;;
    minimal|research)
      echo "=== bundle-$suite ==="
      cargo test --locked --offline --no-default-features --features "bundle-$suite" --lib composition::bundle::tests
      ;;
    *)
      echo "Unknown suite: $suite (use mmdb, workspace, desktop, minimal, research)" >&2
      exit 2
      ;;
  esac
done
