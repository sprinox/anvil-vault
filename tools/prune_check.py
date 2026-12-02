"""Verify range deletion on a private copy of a completed sequence benchmark."""
import argparse
from contextlib import closing
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

from sequence import inventory
from prune_fixture import copy_v3


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("exe", "repo", "last_source", "scratch_parent"):
        parser.add_argument(arg, type=Path)
    parser.add_argument("--strict-append", action="store_true", help="test a conflicting append during restore, then retry strictly on the copy")
    parser.add_argument("--durable", action="store_true", help="sync the post-prune restore before returning")
    args = parser.parse_args()
    if not __debug__:
        parser.error("this validation uses assertions; run without Python -O")
    with tempfile.TemporaryDirectory(dir=args.scratch_parent.resolve()) as scratch:
        work = Path(scratch)
        repo = work / "repo"
        copy_v3(args.repo, repo)

        def command(name, *tail):
            return [args.exe.resolve(), name, repo, *map(str, tail)]

        def run(name, *tail):
            start = time.perf_counter()
            output = subprocess.check_output(command(name, *tail), text=True).strip()
            print(f"{name}: {time.perf_counter() - start:.3f} s", flush=True)
            return output

        def listed():
            return [int(line.split()[0]) for line in run("list").splitlines()]

        ids = listed()
        assert len(ids) >= 5
        if args.strict_append:
            before = work / "before"
            start = time.perf_counter()
            with subprocess.Popen(command("restore", ids[-1], before)) as reader:
                while not any(work.glob(".anvil-restore-*")):
                    if reader.poll() is not None or time.perf_counter() - start > 30:
                        raise RuntimeError("could not observe an active restore")
                    time.sleep(0.005)
                attempt = time.perf_counter()
                conflict = subprocess.run(command("backup", args.last_source, "--strict"), capture_output=True, text=True)
                assert conflict.returncode != 0 and not conflict.stdout and "repository busy" in conflict.stderr, conflict
                print(f"conflicting append refused: {time.perf_counter() - attempt:.3f} s", flush=True)
                assert listed() == ids
                if reader.wait() != 0:
                    raise RuntimeError("concurrent restore failed")
            print(f"ordinary restore: {time.perf_counter() - start:.3f} s", flush=True)
            assert inventory(before) == inventory(args.last_source)
            appended = int(run("backup", args.last_source, "--strict"))
            assert appended == ids[-1] + 1 and listed() == ids + [appended]
            with closing(sqlite3.connect((repo / "vault.db").as_uri() + "?mode=ro", uri=True)) as db:
                roots = db.execute("SELECT root FROM snapshots WHERE id IN (?,?)", (ids[-1], appended)).fetchall()
                assert len(roots) == 2 and roots[0] == roots[1]
            ids.append(appended)
        last = ids[-1]
        assert run("delete", ids[0]) == "deleted 1"
        assert run("delete", ids[len(ids) // 2]) == "deleted 1"
        assert run("delete-range", ids[1], ids[-2]) == f"deleted {len(ids) - 3}"
        assert listed() == [last]
        print(run("verify"), flush=True)
        run("restore", last, work / "out", *(["--durable"] if args.durable else []))
        assert inventory(work / "out") == inventory(args.last_source)
        print(f"Snapshot {last} matches paths, directories and SHA-256 after pruning.", flush=True)
        assert run("delete", last) == "deleted 1"
        assert run("verify") == "verified 0 snapshots, 0 objects"
        print("Last reference released; no unreachable frames remain.", flush=True)


if __name__ == "__main__":
    main()
