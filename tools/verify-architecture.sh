#!/usr/bin/env bash
# Single-repository workspace verification with cached Cargo dependencies.
set -euo pipefail
export RUSTUP_AUTO_INSTALL=0
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

suites=("$@")
if (( ${#suites[@]} == 0 )); then
  suites=(mmdb nucleus-core workspace minimal research)
fi

for suite in "${suites[@]}"; do
  case "$suite" in
    mmdb)
      echo "=== mmdb ==="
      cargo test --locked --offline -p mmdb -p mmdb-core -p mmdb-storage -p mmdb-vector -p mmdb-graph -p mmdb-blob -p mmdb-catalog -p mmdb-query
      ;;
    nucleus-core)
      echo "=== nucleus-core ==="
      cargo test --locked --offline -p nucleus-core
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
      echo "Unknown suite: $suite (use mmdb, nucleus-core, workspace, desktop, minimal, research)" >&2
      exit 2
      ;;
  esac
done
