#!/usr/bin/env bash
# Single-repository workspace verification with cached Cargo dependencies.
set -euo pipefail
export RUSTUP_AUTO_INSTALL=0
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

# Panel adapters get actions and projections from the host, including for
# multiline imports, dynamic imports and re-exports.
if grep -rEn "['\"]([^'\"]*/)?(bridge|store)(\.tsx?)?['\"]" desktop/src/panels; then
  echo "Panels must use PanelContext instead of importing bridge or store" >&2
  exit 1
fi

suites=("$@")
if (( ${#suites[@]} == 0 )); then
  suites=(mmdb workspace profiles)
fi

for suite in "${suites[@]}"; do
  case "$suite" in
    mmdb)
      echo "=== mmdb ==="
      cargo test --locked --offline -p mmdb
      ;;
    core)
      echo "=== core ==="
      cargo test --locked --offline --workspace --exclude miumiu-native
      ;;
    workspace)
      echo "=== workspace ==="
      cargo test --locked --offline --workspace
      ;;
    desktop)
      echo "=== desktop ==="
      cargo test --locked --offline --workspace --features desktop
      ;;
    profiles)
      echo "=== runtime profiles ==="
      cargo test --locked --offline -p miumiu --lib runtime_profile
      # The core grant, digest and attenuation tests live in feature::tests.
      cargo test --locked --offline -p miumiu-core profiles -- feature::tests
      ;;
    minimal|research)
      echo "=== bundle-$suite ==="
      cargo test --locked --offline --no-default-features --features "bundle-$suite" --lib composition::bundle::tests
      ;;
    *)
      echo "Unknown suite: $suite (use mmdb, core, workspace, desktop, profiles, minimal, research)" >&2
      exit 2
      ;;
  esac
done
