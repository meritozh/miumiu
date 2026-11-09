#!/usr/bin/env python3
"""Isolated daemon harness for native-desktop acceptance.

Boots the *real* production `miumiu` daemon against a throwaway data root,
with its LLM provider pointed at the in-process `LlmFixture` (no paid API,
no secret, no external network). Configuration is performed through the real
`POST /v1/setup` endpoint — the same path the desktop setup window uses — so
we never hand-edit the runtime config and never fork the production boot.

Safety properties (see README "Harness safety"):
  * The daemon subprocess gets a SCRUBBED environment: only PATH/HOME/LANG/
    TZ plus MIUMIU_DAEMON_DATA_ROOT/RUST_LOG. All provider key env vars
    (OPENROUTER_API_KEY, ANTHROPIC_API_KEY, OPENAI_API_KEY, ...) are dropped
    so a dev shell's real keys can never leak into the test.
  * Data roots live under this script's own `.runs/<timestamp>/` scratch dir,
    NOT the system $TMPDIR. They are PRESERVED after the run (daemon logs,
    capability file, transcripts) for inspection — clean up by hand or with
    `MIUMIU_E2E_CLEAN=1`.
  * Teardown signals ONLY the exact daemon pid this harness spawned; it never
    scans pids, never pkill's, never touches a root it didn't create.

Layout on disk:
    <runs_dir>/<run_id>/config.json
    <runs_dir>/<run_id>/state-v2/memory-operator.capability
    <runs_dir>/<run_id>/run/miumiu.pid
    <runs_dir>/<run_id>/daemon.stdout.log

The returned `DaemonClient` talks plain HTTP to the real daemon on 127.0.0.1.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time
from datetime import datetime
from dataclasses import dataclass

from daemon_client import (
    DaemonClient,
    wait_for_capability,
    wait_for_health,
)
from llm_fixture import LlmFixture

# A catalog-valid openrouter model id (from assets/catalog-default.json).
# The fixture ignores the model name; we only need the daemon's registry to
# accept it during /v1/setup validation.
SETUP_MODEL = "anthropic/claude-3.5-haiku"
CANARY_KEY = "E2E_FIXTURE_KEY_not_a_real_secret_0001"

# Provider key env vars that must NOT leak from the caller's shell into the
# daemon. Anything matching these (case-insensitive, plus a few common
# aliases) is dropped from the subprocess environment.
_KEY_ENV_BLOCKLIST = {
    "OPENROUTER_API_KEY", "OPENROUTER_KEY",
    "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY", "OPENAI_BASE_URL",
    "AZURE_OPENAI_API_KEY", "AZURE_OPENAI_ENDPOINT",
    "GOOGLE_API_KEY", "GEMINI_API_KEY", "GROQ_API_KEY",
    "MISTRAL_API_KEY", "DEEPSEEK_API_KEY", "XAI_API_KEY",
}

_HARNESS_DIR = os.path.dirname(os.path.abspath(__file__))
RUNS_DIR = os.path.join(_HARNESS_DIR, ".runs")


def _free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def _default_bin() -> str:
    candidates = [
        os.environ.get("MIUMIU_BIN"),
        Path(_HARNESS_DIR).parents[1] / "target/debug/miumiu",
        Path(_HARNESS_DIR).parents[1] / "target/release/miumiu",
    ]
    for c in candidates:
        if c and os.path.exists(c) and os.access(c, os.X_OK):
            return c
    raise SystemExit(
        "cannot locate miumiu binary. Set MIUMIU_BIN=/path/to/miumiu and retry."
    )


def _scrubbed_env(root: str) -> dict:
    """Build a minimal env for the daemon subprocess.

    Deliberately NOT os.environ.copy(): we take only the vars a process needs
    to run, and explicitly drop provider credentials. This guarantees the
    daemon cannot reach a real upstream even if the host shell exports keys.
    """
    keep = {}
    for k in ("PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TMP", "TEMP",
              "TZ", "USER", "LOGNAME"):
        v = os.environ.get(k)
        if v:
            keep[k] = v
    home = Path(root) / "home"
    home.mkdir(mode=0o700)
    keep["HOME"] = str(home)
    keep["MIUMIU_DAEMON_DATA_ROOT"] = root
    keep["RUST_LOG"] = os.environ.get("MIUMIU_E2E_LOG", "warn")
    # Belt-and-braces: block any key-shaped var.
    out = {}
    for k, v in keep.items():
        if k.upper() in _KEY_ENV_BLOCKLIST:
            continue
        if k.upper().endswith("_API_KEY") or k.upper().endswith("_TOKEN"):
            continue
        out[k] = v
    return out


def _new_run_root() -> str:
    os.makedirs(RUNS_DIR, exist_ok=True)
    stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    root = os.path.join(RUNS_DIR, f"{stamp}-{os.getpid()}")
    os.makedirs(root, exist_ok=False)
    return root


@dataclass
class Harness:
    binary: str
    root: str
    run_id: str
    daemon_port: int
    proc: subprocess.Popen
    fixture: LlmFixture
    client: DaemonClient
    base_url: str

    def teardown(self) -> None:
        # 1. Stop ONLY the daemon pid we spawned. No pid scanning, no pkill.
        try:
            if self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=5)
        except Exception:
            pass
        # 2. Stop the in-process LLM fixture.
        try:
            self.fixture.stop()
        except Exception:
            pass
        # 3. Preserve the data root + logs by default; only wipe if the caller
        #    opted in via MIUMIU_E2E_CLEAN=1.
        if os.environ.get("MIUMIU_E2E_CLEAN") == "1":
            shutil.rmtree(self.root, ignore_errors=True)
        else:
            print(f"[harness] preserved run root: {self.root}", file=sys.stderr)


def start_harness(verbose: bool = False, *, enable_work: bool = False) -> Harness:
    bin_path = _default_bin()
    daemon_port = _free_port()
    root = _new_run_root()
    run_id = os.path.basename(root)

    # 1. Minimal config: only daemon.port. Missing `llm` => daemon boots into
    #    setup mode on OUR port (avoids clashing with a real daemon on 3141).
    config_path = os.path.join(root, "config.json")
    with open(config_path, "w", encoding="utf-8") as f:
        config = {"daemon": {"port": daemon_port}}
        if enable_work:
            grants = ["workspace/read", "workspace/write", "knowledge/memory", "orchestration/work"]
            config["agents"] = {"defaultProfile":"desktop-acceptance", "profiles": {
                "desktop-acceptance": {"id":"desktop-acceptance", "revision":1,
                                       "features":[{"id": g, "feature": g, "config": None} for g in grants]}}}
        json.dump(config, f)

    # 2. LLM fixture.
    fixture = LlmFixture()
    fixture.start()
    if verbose:
        print(f"[harness] llm fixture on {fixture.base_url}", file=sys.stderr)
        print(f"[harness] data root: {root}", file=sys.stderr)

    # 3. Spawn the production daemon in foreground with a SCRUBBED env.
    env = _scrubbed_env(root)
    log_path = os.path.join(root, "daemon.stdout.log")
    log_fh = open(log_path, "wb")
    proc = subprocess.Popen(
        [bin_path, "service", "start", "--foreground"],
        env=env,
        stdout=log_fh,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
        cwd=root,
    )

    log_fh.close()
    base_url = f"http://127.0.0.1:{daemon_port}"
    try:
        # 4. Wait for setup-mode health.
        health = wait_for_health(base_url, timeout=45.0)
        if verbose:
            print(f"[harness] setup health: {health}", file=sys.stderr)

        # 5. Read the per-install capability (created by setup-mode server).
        cap_path = os.path.join(root, "state-v2", "memory-operator.capability")
        capability = wait_for_capability(cap_path, timeout=15.0)

        authed = DaemonClient(base_url, capability)

        # 6. Drive the real /v1/setup endpoint. (Setup mode enforces the
        #    capability header too — see daemon/setup.rs auth layer.)
        setup_body = {
            "provider": "openrouter",
            "apiKey": CANARY_KEY,
            "baseUrl": fixture.base_url,
            "model": SETUP_MODEL,
            "addCuaMcp": False,
            "cuaPath": None,
        }
        resp = authed._request("POST", "/v1/setup", body=setup_body, timeout=60.0)
        setup_out = json.loads(resp.read().decode("utf-8"))
        if verbose:
            print(f"[harness] /v1/setup -> {setup_out}", file=sys.stderr)
        if not setup_out.get("saved"):
            raise RuntimeError(f"/v1/setup did not save: {setup_out}")

        # 7. Wait for runtime to become ready on the SAME port.
        deadline = time.time() + 45.0
        last = None
        while time.time() < deadline:
            try:
                h = json.loads(
                    __import__("urllib.request", fromlist=["urlopen"])
                    .urlopen(f"{base_url}/health", timeout=1.0)
                    .read()
                )
                if h.get("status") == "ok":
                    break
                last = h
            except Exception as e:  # noqa: BLE001
                last = e
            time.sleep(0.25)
        else:
            raise RuntimeError(f"daemon never reached status=ok; last={last}")

        client = DaemonClient(base_url, capability)
        return Harness(
            binary=os.path.abspath(bin_path),
            root=root,
            run_id=run_id,
            daemon_port=daemon_port,
            proc=proc,
            fixture=fixture,
            client=client,
            base_url=base_url,
        )
    except Exception:
        # Best-effort cleanup on failure: kill only the proc we just started.
        try:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)
        except Exception:
            pass
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        fixture.stop()
        raise
