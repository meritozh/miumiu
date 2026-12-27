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

# The harness builds the same with or without Work: the task that owns a
# round reaches it only through the ports in src/harness/round.rs.
echo "=== harness boundary ==="
if grep -rn -- 'feature-work' src/harness; then
  echo "src/harness must not name feature-work; route Work through src/harness/round.rs" >&2
  exit 1
fi
# Nor does it name Work's module: what it keeps of a round has the owner's
# shape (OwnerReport) or its own (Spend, RoundMeter). Each file is read whole,
# so a path to `work` matches however its import is laid out: `crate::work`,
# any `super::...::work` (from src/harness that is crate::work, or a
# harness::work that does not exist), and `work` anywhere in a grouped
# `use crate::{...}` or `use super::...::{...}` up to its `;`, on any of its
# lines. That last form also trips on `work` nested under another module of
# the group, or in a comment inside it. `miumiu_contracts::work` stays
# allowed.
if ! find src/harness -name '*.rs' -print0 | xargs -0 perl -0777 -ne '
  while (/\b(?:crate|super)(?:::super)*::(?:\{(?:[^;]*?[^[:alnum:]_:])?)?work\b/sg) {
    printf "%s:%d\n", $ARGV, 1 + (substr($_, 0, $-[0]) =~ tr/\n//);
    $found = 1;
  }
  END { exit($found ? 1 : 0) }'; then
  echo "src/harness must not name crate::work; route Work through src/harness/round.rs" >&2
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
