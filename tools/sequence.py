"""Run production CLI, restore each revision, compare SHA-256 and existing Prime measurements."""
from repo_measure import repository_sizes

import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def counters(stderr):
    result = {}
    for line in stderr.splitlines():
        if line.startswith(("wall_ms=", "verify_cache_hits=")):
            for pair in line.split():
                key, value = pair.split("=", 1)
                result[key] = int(value)
    return result


def inventory(root):
    if not root.is_dir():
        raise NotADirectoryError(root)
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
    parser.add_argument("--profile-memory", action="store_true", help="record Windows process peak working set")
    parser.add_argument("--stats", action="store_true", help="record per-command ANVIL_STATS counters and verify.json")
    parser.add_argument("--strict", action="store_true", help="use strict verification before each backup commit")
    parser.add_argument("--durable", action="store_true", help="sync restored files and directories")
    parser.add_argument("--restore-ends", action="store_true", help="restore first and last, verify all stored objects at the end")
    opts = parser.parse_args()
    with opts.prime_csv.open(encoding="utf-8-sig", newline="") as f:
        baseline = [r for r in csv.DictReader(f) if r["engine"] == "prime"]
    if not baseline or (opts.count is not None and opts.count < 1):
        parser.error("select at least one Prime snapshot")
    opts.output.mkdir(parents=True, exist_ok=False)
    repo = opts.output / "repo"
    exe = opts.exe.resolve()
    env = {**os.environ, "ANVIL_STATS": "1"} if opts.stats else None

    def run(*args):
        start = time.perf_counter()
        peak = None
        stdout = stderr = ""
        if opts.profile_memory:
            p = subprocess.run([sys.executable, Path(__file__).with_name("memory_windows.py"), "--", exe, *args], stdout=subprocess.PIPE, text=True, env=env)
            if p.returncode:
                raise RuntimeError(f"{args[0]} failed: {p.stdout}")
            result = json.loads(p.stdout)
            peak, stdout, stderr = result["peak_working_set"], result["stdout"], result["stderr"]
        elif opts.stats:
            p = subprocess.run([exe, *args], capture_output=True, text=True, env=env)
            if p.returncode:
                raise RuntimeError(f"{args[0]} failed: {p.stderr}")
            stdout, stderr = p.stdout.strip(), p.stderr
        else:
            subprocess.run([exe, *args], check=True, stdout=subprocess.DEVNULL)
        return round(time.perf_counter() - start, 3), peak, counters(stderr) if opts.stats else {}, stdout

    run("init", repo)
    (repo / "vault.conf").write_text(f"compression={opts.compression}\n", encoding="utf8")
    rows = []
    def checkpoint():
        (opts.output / "results.json").write_text(json.dumps(rows, indent=2), encoding="utf8")

    for entry in baseline[:opts.count]:
        name = entry["snapshot"]
        source = opts.snapshots / name
        backup_time, peak, stats, _ = run("backup", repo, source, *(["--strict"] if opts.strict else []))
        row = dict(snapshot=name, backup_s=backup_time, restore_s=None,
                   **repository_sizes(repo),
                   prime_bytes=int(entry["repo_bytes"]), sha256_verified=False)
        if peak is not None:
            row["backup_peak_ws"] = peak
        if opts.strict:
            row["strict"] = True
        if opts.stats:
            row["backup_stats"] = stats
        rows.append(row)
        print(json.dumps(row), flush=True)
        checkpoint()
    for rev, row in enumerate(rows, 1):
        if not opts.restore_ends or rev in (1, len(rows)):
            source = opts.snapshots / row["snapshot"]
            with tempfile.TemporaryDirectory(dir=opts.output) as td:
                dest = Path(td) / "restored"
                restore_time, peak, stats, _ = run("restore", repo, str(rev), dest, *(["--durable"] if opts.durable else []))
                if inventory(source) != inventory(dest):
                    raise RuntimeError(f"mismatch in snapshot {row['snapshot']}")
            row.update(restore_s=restore_time, sha256_verified=True)
            if peak is not None:
                row["restore_peak_ws"] = peak
            if opts.durable:
                row["durable"] = True
            if opts.stats:
                row["restore_stats"] = stats
            print(json.dumps(row), flush=True)
            checkpoint()
    elapsed, peak, stats, summary = run("verify", repo)
    if opts.stats:
        report = dict(verify_s=elapsed, summary=summary, stats=stats)
        if peak is not None:
            report["peak_ws"] = peak
        (opts.output / "verify.json").write_text(json.dumps(report, indent=2), encoding="utf8")
    (opts.output / "verified").touch()


if __name__ == "__main__":
    main()
