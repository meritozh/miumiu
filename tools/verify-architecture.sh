#!/usr/bin/env bash
# Run from a sibling checkout layout with Cargo dependencies cached.
# With no arguments, run every gate. Each suite keeps its native test scope.
set -euo pipefail
export RUSTUP_AUTO_INSTALL=0
root="$(cd "$(dirname "$0")/.." && pwd)"
if [[ "${1:-}" == --manifest ]]; then
  manifest="${2:?--manifest requires a composition.json path}"
  shift 2
  python3 "$root/tools/composition-manifest.py" --verify "$manifest"
else
  # Preserve the recorded three-repository inputs after retiring the acceptance files.
  recorded='4b28c3cba4a9ceb90808c2af6acbf6956208af14:docs/acceptance/2026-11-10/plugin-desktop/composition.json'
  if ! git -C "$root" cat-file -e "$recorded"; then
    echo "Recorded manifest unavailable in local Git history. Supply --manifest PATH." >&2
    exit 1
  fi
  git -C "$root" cat-file blob "$recorded" | python3 "$root/tools/composition-manifest.py" --verify /dev/stdin
fi
rustup_bin="${RUSTUP_BIN:-$(command -v rustup)}"
if [[ -z "${RUSTUP_BIN:-}" && -x "$HOME/.cargo/bin/rustup" ]]; then rustup_bin="$HOME/.cargo/bin/rustup"; fi
logdir="$(mktemp -d "${TMPDIR:-/tmp}/architecture-verification.XXXXXXXX")"
echo "Test logs: $logdir"
run_suite() (
  local suite="$1" repo="$2" channel toolchain cargo_path rustc_path actual
  shift 2
  cd "$repo"
  channel="$(sed -n 's/^channel = "\([^"]*\)"/\1/p' rust-toolchain.toml)"
  [[ -n "$channel" ]]
  local installed
  installed="$("$rustup_bin" toolchain list)"
  for toolchain in "$channel" stable; do
    awk -v p="$toolchain" '$1==p || index($1,p "-")==1 {found=1} END {exit !found}' <<<"$installed" || continue
    cargo_path="$("$rustup_bin" which --toolchain "$toolchain" cargo 2>/dev/null)" || continue
    rustc_path="$(dirname "$cargo_path")/rustc"
    [[ -x "$rustc_path" ]] || continue
    actual="$("$rustc_path" --version)"
    if [[ "$actual " == "rustc $channel "* ]]; then
      export PATH="$(dirname "$cargo_path"):$PATH" RUSTUP_TOOLCHAIN="$toolchain"
      echo "$suite: $actual"
      "$cargo_path" test --locked --offline "$@" >"$logdir/$suite.log" 2>&1 || { tail -40 "$logdir/$suite.log"; return 1; }
      awk '/^test result:/{print}' "$logdir/$suite.log"
      return
    fi
  done
  echo "Missing Rust $channel for $repo" >&2
  return 1
)
if (( $# == 0 )); then set -- mmdb nucleus desktop minimal research; fi
for suite do
  case "$suite" in
    mmdb|nucleus) run_suite "$suite" "$root/../$suite" --workspace ;;
    desktop) run_suite desktop "$root" --workspace --features desktop ;;
    minimal|research) run_suite "$suite" "$root" --no-default-features --features "bundle-$suite" --lib composition::bundle::tests ;;
    *) echo "Unknown suite: $suite (use mmdb, nucleus, desktop, minimal, research)" >&2; exit 2 ;;
  esac
done
