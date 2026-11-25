"""Run production CLI, restore each revision, compare SHA-256 and existing Prime measurements."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def inventory(root):
    tree = {}
    for p in root.rglob("*"):
        name = p.relative_to(root).as_posix()
        if p.is_dir():
            tree[name] = None
        else:
            with p.open("rb") as f:
                tree[name] = hashlib.file_digest(f, "sha256").hexdigest()
    return tree


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("exe", "snapshots", "prime_csv", "output"):
        parser.add_argument(arg, type=Path)
    parser.add_argument("--compression", choices=("zstd", "lzma2"), default="zstd")
    parser.add_argument("--count", type=int)
    parser.add_argument("--restore-ends", action="store_true", help="restore first and last, verify all stored objects at the end")
    opts = parser.parse_args()
    opts.output.mkdir(parents=True, exist_ok=False)
    repo = opts.output / "repo"
    exe = opts.exe.resolve()

    def run(*args):
        start = time.perf_counter()
        subprocess.run([exe, *args], check=True, stdout=subprocess.DEVNULL)
        return round(time.perf_counter() - start, 3)

    run("init", repo)
    (repo / "vault.conf").write_text(f"compression={opts.compression}\n", encoding="utf8")
    with opts.prime_csv.open(encoding="utf-8-sig", newline="") as f:
        baseline = [r for r in csv.DictReader(f) if r["engine"] == "prime"]
    rows = []
    for rev, entry in enumerate(baseline[:opts.count], 1):
        name = entry["snapshot"]
        source = opts.snapshots / name
        backup_time = run("backup", repo, source)
        restore_time = None
        if not opts.restore_ends or rev in (1, len(baseline[:opts.count])):
            with tempfile.TemporaryDirectory(dir=opts.output) as td:
                dest = Path(td) / "restored"
                restore_time = run("restore", repo, str(rev), dest)
                if inventory(source) != inventory(dest):
                    raise RuntimeError(f"mismatch in snapshot {name}")
        row = dict(snapshot=name, backup_s=backup_time, restore_s=restore_time,
                   repo_bytes=sum(p.stat().st_size for p in repo.iterdir() if p.is_file()),
                   prime_bytes=int(entry["repo_bytes"]), sha256_verified=restore_time is not None)
        rows.append(row)
        print(json.dumps(row), flush=True)
        (opts.output / "results.json").write_text(json.dumps(rows, indent=2), encoding="utf8")
    run("verify", repo)
    (opts.output / "verified").touch()


if __name__ == "__main__":
    main()
