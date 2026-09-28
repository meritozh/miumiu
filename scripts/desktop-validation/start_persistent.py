#!/usr/bin/env python3
"""Boot an isolated fixture-backed daemon and keep it running for GUI testing.

Writes the isolated root path to .gui-root-path so MiumiuE2E.app can pin the
window to it. Runs forever until Ctrl-C; on exit tears down the daemon.
"""
import os
import signal
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import start_harness

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT_FILE = os.path.join(HERE, ".gui-root-path")


def main():
    h = start_harness(verbose=True)
    with open(ROOT_FILE, "w") as f:
        f.write(h.root)
    print(f"[persistent] isolated root: {h.root}")
    print(f"[persistent] daemon: {h.base_url}")
    print(f"[persistent] .app pinned to this root; launch MiumiuE2E.app now. Ctrl-C to stop.")

    def _stop(*_):
        print("\n[persistent] tearing down…")
        h.teardown()
        try:
            os.remove(ROOT_FILE)
        except OSError:
            pass
        sys.exit(0)

    signal.signal(signal.SIGINT, _stop)
    signal.signal(signal.SIGTERM, _stop)
    while True:
        time.sleep(1)


if __name__ == "__main__":
    main()
