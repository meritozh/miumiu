#!/usr/bin/env python3
"""Entrypoint for native-desktop E2E acceptance.

Usage:
    python3 run.py                 # run all scenarios
    python3 run.py s01_send_cancel # run one scenario
    python3 run.py --list          # list scenario names

Boots an isolated daemon + LLM fixture, runs the selected scenario(s) against
the real DaemonClient HTTP surface, then tears everything down. The data root
(including daemon logs and a per-run result.json) is preserved under
scripts/desktop-validation/.runs/<run_id>/ for later inspection.

This deliberately does NOT launch the GPUI window. GUI-level acceptance
(real window, screenshots, keyboard) runs later with `miumiu-desktop` and
the macOS GUI automation skill — see README.md.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
import time
import traceback

from harness import start_harness
from scenarios import SCENARIOS


def main() -> int:
    args = [a for a in sys.argv[1:] if not a.startswith("-")]
    if "--list" in sys.argv:
        for name in SCENARIOS:
            print(name)
        return 0

    selected = list(args) if args else list(SCENARIOS.keys())
    for name in selected:
        if name not in SCENARIOS:
            print(f"unknown scenario: {name}", file=sys.stderr)
            print(f"choose from: {', '.join(SCENARIOS)}", file=sys.stderr)
            return 2

    print("[run] booting isolated daemon harness…")
    h = start_harness(verbose=True)
    results = []
    failed = 0
    try:
        for name in selected:
            print(f"[run] ▶ {name}")
            t0 = time.time()
            entry = {"scenario": name, "ok": False, "error": None, "seconds": 0.0}
            try:
                SCENARIOS[name](h)
                entry["ok"] = True
                entry["seconds"] = round(time.time() - t0, 3)
                print(f"[run] ✔ {name}  ({entry['seconds']:.2f}s)")
            except Exception as e:  # noqa: BLE001
                failed += 1
                entry["error"] = f"{type(e).__name__}: {e}"
                entry["seconds"] = round(time.time() - t0, 3)
                print(f"[run] ✘ {name}: {e}", file=sys.stderr)
                traceback.print_exc()
            results.append(entry)
    finally:
        # Persist a per-run result.json next to the daemon logs.
        summary = {
            "run_id": h.run_id,
            "binary": h.binary,
            "binary_sha256": hashlib.sha256(Path(h.binary).read_bytes()).hexdigest(),
            "root": h.root,
            "base_url": h.base_url,
            "fixture_stats": h.fixture.stats(),
            "results": results,
            "failed": failed,
        }
        try:
            with open(f"{h.root}/result.json", "w", encoding="utf-8") as f:
                json.dump(summary, f, ensure_ascii=False, indent=2)
        except Exception:
            pass
        print("[run] tearing down harness…")
        h.teardown()

    print(f"[run] run root: {h.root}")
    print(f"[run] result: {h.root}/result.json")
    if failed:
        print(f"[run] {failed} scenario(s) FAILED")
        return 1
    print("[run] all selected scenarios PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
