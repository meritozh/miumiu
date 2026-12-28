#!/usr/bin/env bash
# Single-repository workspace verification with cached Cargo dependencies.
set -euo pipefail
export RUSTUP_AUTO_INSTALL=0
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

echo "=== foundation layers ==="
# A scan error must fail the check just as a match does.
reject_matches() {
  local reason="$1"
  shift
  if rg -n "$@"; then
    echo "$reason" >&2
    exit 1
  else
    local status=$?
    if (( status != 1 )); then exit "$status"; fi
  fi
}

if [[ -e crates/miumiu-contracts ]]; then
  echo "Domain types belong in miumiu-core and wire types in miumiu-client" >&2
  exit 1
fi
reject_matches "Retired execution or projection dependency" \
  'crate::harness|crate::runtime|mmdb::context|StateStore|AttemptLedger|AttemptCoordinator|projection_retry|RunEngine|retryProjection|abandonProjection|ProjectionCard|miumiu[-_]contracts' \
  Cargo.toml Cargo.lock src crates desktop locales
reject_matches "Desktop IPC must use the private RPC protocol" \
  '(/v[12]/|x-miumiu-api-version|MIUMIU_DAEMON_TOKEN|memory_operator_capability|pid_file|axum::|reqwest::)' \
  src/rpc src/main.rs src/memory crates/miumiu-client crates/miumiu-native desktop locales
reject_matches "Only the production host may enable Magpie discovery" \
  'Upstream::magpie\(|MagpieLocator::from_environment\(' src crates tests \
  --glob '!src/rpc/host.rs' --glob '!src/llm/magpie.rs' --glob '!crates/plugin-config/src/magpie.rs'
reject_matches "Store access must go through the kernel" \
  'mmdb::Store\b|commit_setting' src --glob '!src/kernel/**' --glob '!src/composition/**'

# Match exact package names, including transitive dependencies.
core_tree=$(cargo tree --locked --offline --color never --prefix none -p miumiu-core)
reject_matches "Core must be independent of async runtime, storage and HTTP" \
  '^(tokio|fjall|reqwest|axum) v' <<< "$core_tree"
client_tree=$(cargo tree --locked --offline --color never --prefix none -p miumiu-client)
reject_matches "The desktop RPC client must not use HTTP" '^(reqwest|axum) v' <<< "$client_tree"
native_tree=$(cargo tree --locked --offline --color never --prefix none -p miumiu-native)
reject_matches "The native bridge cannot depend on the application" '^miumiu v' <<< "$native_tree"
if ! grep -q '^miumiu-client v' <<< "$native_tree"; then
  echo "The native bridge must use miumiu-client" >&2
  exit 1
fi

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
    profiles)
      echo "=== runtime profiles ==="
      cargo test --locked --offline -p miumiu --lib runtime_profile
      # The core grant, digest and attenuation tests live in feature::tests.
      cargo test --locked --offline -p miumiu-core profiles -- feature::tests
      ;;
    *)
      echo "Unknown suite: $suite (use mmdb, core, workspace, profiles)" >&2
      exit 2
      ;;
  esac
done
