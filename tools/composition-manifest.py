#!/usr/bin/env python3
"""Identify the exact local Cargo inputs used for the three-repository build.
Capture: python3 tools/composition-manifest.py > composition.json
Verify:  python3 tools/composition-manifest.py --verify composition.json
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
SOURCE_DIRS = {"src", "crates", "examples", "tests", "assets", "wit", ".cargo"}
SOURCE_FILES = {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "build.rs"}

def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args])

def digest(data):
    return hashlib.sha256(data).hexdigest()

def composition():
    repos = {}
    for name in ("miumiu", "mmdb", "nucleus"):
        repo = ROOT if name == "miumiu" else ROOT.parent / name
        files = {}
        candidates = sorted(set(git(repo, "ls-files", "-co", "--exclude-standard", "-z").decode().split("\0")))
        for name_in_repo in candidates:
            path = repo / name_in_repo
            if not name_in_repo or not path.is_file():
                continue
            if name_in_repo.split("/")[0] not in SOURCE_DIRS and name_in_repo not in SOURCE_FILES:
                continue
            if path.is_symlink():
                raise ValueError(f"cannot bind a symlink as a regular source: {name}/{name_in_repo}")
            files[name_in_repo] = digest(path.read_bytes())
        if not SOURCE_FILES.difference({"build.rs"}).issubset(files):
            raise ValueError(f"missing Cargo or toolchain input: {name}")
        lines = "".join(f"{p}\t{h}\n" for p, h in files.items())
        repos[name] = {"head": git(repo, "rev-parse", "HEAD").decode().strip(),
                       "inputs_sha256": digest(lines.encode()), "files": files}
    return {"format": 1, "source_layout": "sibling checkout roots",
            "application_toolchain": "1.99.1", "independent_library_toolchain": "1.97.1", "repositories": repos}

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify", type=Path)
    args = parser.parse_args()
    actual = composition()
    if not args.verify:
        print(json.dumps(actual, ensure_ascii=False, indent=2))
        return 0
    expected = json.loads(args.verify.read_text())
    # Capture stores the checkout HEAD before the reviewed files are committed.
    # A descendant can reproduce that checkout only if every recorded input matches.
    for name, repo in actual["repositories"].items():
        baseline = expected.get("repositories", {}).get(name, {}).get("head")
        if baseline == repo["head"] or not isinstance(baseline, str):
            continue
        if len(baseline) not in (40, 64) or any(c not in "0123456789abcdef" for c in baseline):
            continue
        root = ROOT if name == "miumiu" else ROOT.parent / name
        if subprocess.run(["git", "-C", str(root), "merge-base", "--is-ancestor",
                           baseline, repo["head"]], check=False).returncode == 0:
            repo["head"] = baseline
    if expected == actual:
        print("Verified all three checkout inputs and lockfiles.")
        return 0
    for name, repo in actual["repositories"].items():
        prior = expected.get("repositories", {}).get(name, {})
        if prior.get("head") != repo["head"]:
            print(f"{name}: different HEAD", file=sys.stderr)
        old = prior.get("files", {})
        for path in sorted(repo["files"].keys() | old.keys()):
            if old.get(path) != repo["files"].get(path):
                print(f"{name}/{path}: input mismatch", file=sys.stderr)
    return 1

if __name__ == "__main__":
    sys.exit(main())
