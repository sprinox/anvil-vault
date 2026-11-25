"""Independently SHA-256 check existing snapshots against their source directories."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from sequence import inventory


def main():
    exe, repo, source, report = (Path(arg).resolve() for arg in sys.argv[1:5])
    first = int(sys.argv[5])
    rows = []
    for arg in sys.argv[6:]:
        rev = int(arg)
        with tempfile.TemporaryDirectory(dir=report.parent) as tmp:
            out = Path(tmp) / "out"
            start = time.perf_counter()
            proc = subprocess.run([sys.executable, Path(__file__).with_name("memory_windows.py"),
                                   exe, "restore", repo, str(rev), out], capture_output=True, text=True, check=True)
            stats = json.loads(proc.stdout)
            elapsed = round(time.perf_counter() - start, 3)
            name = str(first + rev - 1)
            if inventory(out) != inventory(source / name):
                raise RuntimeError(f"restore mismatch: {name}")
            rows.append(dict(snapshot=name, seconds=elapsed, peak_working_set=stats["peak_working_set"],
                             peak_commit=stats["peak_commit"], sha256_verified=True))
            print(rows[-1], flush=True)
            report.write_text(json.dumps(rows, indent=2), encoding="utf8")


if __name__ == "__main__":
    main()
