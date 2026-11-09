#!/usr/bin/env bash
# Thin wrapper: run the desktop-validation suite against an isolated daemon.
#
#   ./run_all.sh                 # all scenarios
#   ./run_all.sh s01_send_cancel # one scenario
#   MIUMIU_BIN=/path/miumiu ./run_all.sh
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE"
exec /usr/bin/env python3 run.py "$@"
