#!/usr/bin/env python3
"""Boot an isolated fixture-backed daemon and keep it running for GUI testing.

Prints a per-run macOS bundle bound to that daemon. Ctrl-C tears down the daemon.
"""
import argparse
import os
import signal
import sys
import time
import plistlib
import shutil
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import start_harness
from llm_fixture import Behavior

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT_FILE = os.path.join(HERE, ".gui-root-path")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--slow-after-first", action="store_true",
                        help="pace subsequent fixture replies at ten seconds per chunk for native cancellation")
    args = parser.parse_args()
    h = start_harness(verbose=True, enable_work=True)
    if args.slow_after_first:
        h.fixture.state.slow_delay = 10.0
        h.fixture.set_script([Behavior.NORMAL], default=Behavior.SLOW)
    app = Path(h.root) / "MiuMiu Test.app"
    contents = app / "Contents"
    binary = Path(os.environ.get("MIUMIU_DESKTOP_BIN", str(Path(h.binary).with_name("miumiu-desktop"))))
    try:
        (contents / "MacOS").mkdir(parents=True)
        shutil.copy2(binary, contents / "MacOS" / "miumiu-desktop")
        with (contents / "Info.plist").open("wb") as plist:
            plistlib.dump({"CFBundleIdentifier": "com.miumiu.desktop-acceptance." + h.run_id,
                           "CFBundleExecutable": "miumiu-desktop", "CFBundleName": "MiuMiu Test",
                           "CFBundlePackageType": "APPL", "NSHighResolutionCapable": True,
                           "LSEnvironment": {"MIUMIU_DESKTOP_DATA_ROOT": h.root,
                                             "MIUMIU_DAEMON_DATA_ROOT": h.root}}, plist)
    except BaseException:
        h.teardown()
        raise
    with open(ROOT_FILE, "w") as f:
        f.write(h.root)
    print(f"[persistent] isolated root: {h.root}")
    print(f"[persistent] daemon: {h.base_url}")
    print(f"[persistent] app: {app} (Ctrl-C to stop)", flush=True)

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
