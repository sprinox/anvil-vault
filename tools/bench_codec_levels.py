"""Measure encoder levels on slices of a real Minecraft history (Python 3.11+).

SNAPSHOTS is read only; all backups and restores go into temporary directories.
See docs/benchmarks/codec-levels-20261130.md for inputs and interpretation.
"""
import argparse
import ctypes
import hashlib
import json
import os
import platform
import random
import shutil
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing
from pathlib import Path


MCA = ("the_nether/region/r.1.-2.mca", "overworld/entities/r.-1.2.mca", "overworld/poi/r.-1.0.mca")
HOLDOUT = ("overworld/region/r.0.-5.mca", "overworld/entities/r.0.-5.mca", "overworld/poi/r.1.-5.mca")
LEVELS = {"zstd": [3, 5, 9, 12, 16, 19], "lzma2": [1, 3, 4, 5, 6]}
KEYS = {
    ("block", "zstd"): "zstd_level", ("region", "zstd"): "zstd_region_level",
    ("block", "lzma2"): "lzma2_preset", ("region", "lzma2"): "lzma2_region_preset",
}
CONTROLS = dict(zstd_level=5, zstd_region_level=12, lzma2_preset=4, lzma2_region_preset=5)


def sample(source, dest, route, selection):
    world = source / "world"
    files = [world / "dimensions/minecraft" / name for name in selection]
    for directory in ("players/advancements", "players/stats", "data"):
        candidates = (p for p in (world / directory).rglob("*") if p.is_file())
        files.extend(sorted(candidates, key=lambda p: (-p.stat().st_size, p))[:8])
    for path in files:
        out = dest / path.relative_to(world)
        out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, out)
    # 只改变逻辑大小以触发正常写入分流；零块会去重，不能据此计算原始数据压缩率。
    with (dest / "size-selector.zeros").open("wb") as f:
        f.truncate((276 if route == "region" else 24) << 20)


def command(exe, *args):
    start = time.perf_counter()
    with subprocess.Popen([exe, *args], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as p:
        _, stderr = p.communicate()
        elapsed = time.perf_counter() - start
        if p.returncode:
            raise RuntimeError(f"{args[0]} failed: {stderr.decode(errors='replace')}")
        peak = None
        if os.name == "nt":
            from ctypes import wintypes
            from memory_windows import Counters

            info = Counters()
            info.cb = ctypes.sizeof(info)
            query = ctypes.WinDLL("psapi").GetProcessMemoryInfo
            if not query(wintypes.HANDLE(int(p._handle)), ctypes.byref(info), info.cb):
                raise ctypes.WinError()
            peak = info.peak_ws
    return elapsed, peak


def tree(root):
    def digest(p):
        with p.open("rb") as f:
            return hashlib.file_digest(f, "sha256").digest()

    return {p.relative_to(root): digest(p) if p.is_file() else None for p in root.rglob("*")}


def measure(work, exe, sources, route, mode, level, compare):
    repo = work / "repo"
    command(exe, "init", repo)
    workers, budget = ("auto", 4096) if route == "full" else (1, 768)
    config = f"compression={mode}\nworkers={workers}\nmemory_mib={budget}\n"
    if not compare:
        settings = CONTROLS | {KEYS[route, mode]: level}
        config += "".join(f"{k}={v}\n" for k, v in settings.items())
    (repo / "vault.conf").write_text(config, encoding="utf8")
    times, peaks, packs = [], [], []
    for src in sources:
        elapsed, peak = command(exe, "backup", repo, src)
        times.append(round(elapsed, 4))
        peaks.append(peak)
        packs.append(sum(f.stat().st_size for f in (repo / "packs").glob("*.avp")))
    size = sum(p.stat().st_size for p in repo.rglob("*") if p.is_file())
    with closing(sqlite3.connect(repo / "vault.db")) as conn:
        tags = dict(conn.execute("SELECT codec, count(*) FROM frames GROUP BY codec"))
    region_tags = {9, 11} if mode == "zstd" else {10, 12}
    if route != "block" and not region_tags.issubset(tags):
        raise ValueError(f"sample did not exercise full and delta regions: {tags}")
    if route == "block" and (8 not in tags or any(9 <= tag <= 14 for tag in tags)):
        raise ValueError(f"sample did not exercise the block/XOR route: {tags}")
    command(exe, "verify", repo)
    if compare:
        for i, src in enumerate(sources, 1):
            out = work / f"restored-{i}"
            command(exe, "restore", repo, str(i), out)
            if tree(out) != tree(src):
                raise ValueError(f"restored tree differs for snapshot {i}")
    return dict(route=route, mode=mode, level=level, backup_s=times, peak_ws=peaks,
                pack_bytes=packs, repo_bytes=size, codecs=tags)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("exe", type=Path)
    ap.add_argument("snapshots", type=Path)
    ap.add_argument("output", type=Path)
    ap.add_argument("--repeat", type=int, default=2)
    ap.add_argument("--compare", type=Path, metavar="OLD_EXE",
                    help="compare defaults on different MCA files, including restores")
    ap.add_argument("--full-zstd", action="store_true",
                    help="with --compare: use complete 3826/3827 worlds, workers=auto, 4096 MiB")
    args = ap.parse_args()
    if args.full_zstd and not args.compare:
        ap.error("--full-zstd requires --compare OLD_EXE")
    exe = args.exe.resolve(strict=True)
    old = args.compare.resolve(strict=True) if args.compare else None
    source = args.snapshots.resolve(strict=True)
    output = args.output.resolve()
    if args.repeat < 1 or output.exists() or output.is_relative_to(source):
        ap.error("positive repeat count and a new output file outside SNAPSHOTS required")
    if Path(tempfile.gettempdir()).resolve().is_relative_to(source):
        ap.error("choose a temporary directory outside SNAPSHOTS")
    versions = ("3831", "3838") if old else ("3826", "3831")
    if args.full_zstd:
        versions = ("3826", "3827")
    report = dict(platform=platform.platform(), cpu=platform.processor(), versions=versions,
                  repeat=args.repeat, rows=[])
    with tempfile.TemporaryDirectory() as scratch:
        tmp = Path(scratch)
        samples = {}
        if args.full_zstd:
            samples["full"] = [source / v / "world" for v in versions]
            plans = [("full", "zstd", level) for level in ("old", "new")]
        else:
            for route in ("block", "region"):
                samples[route] = [tmp / (route + v) for v in versions]
                for v, dest in zip(versions, samples[route]):
                    sample(source / v, dest, route, HOLDOUT if old else MCA)
            plans = [(route, mode, level) for route in samples for mode, levels in LEVELS.items()
                     for level in (["old", "new"] if old else levels)]
        for rep in range(args.repeat):
            random.Random(7411 + rep).shuffle(plans)
            for route, mode, level in plans:
                with tempfile.TemporaryDirectory(dir=tmp) as work:
                    binary = old if level == "old" else exe
                    row = measure(Path(work), binary, samples[route], route, mode, level, bool(old))
                row["repeat"] = rep + 1
                print(json.dumps(row), flush=True)
                report["rows"].append(row)
                output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf8")


if __name__ == "__main__":
    main()
