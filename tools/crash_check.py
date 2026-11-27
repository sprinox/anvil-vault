"""Kill a real CLI process after its transaction creates significant disk traffic."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def main():
    exe = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as scratch:
        work = Path(scratch)
        repo, world = work / "repo", work / "world"
        world.mkdir()
        keep = b"original snapshot"
        (world / "level.dat").write_bytes(keep)

        def run(*args):
            return subprocess.check_output([exe, *args], text=True).strip()

        def kill_when(args, progress):
            p = subprocess.Popen([exe, *args], stdout=subprocess.DEVNULL)
            until = time.monotonic() + 60
            while p.poll() is None:
                if progress():
                    p.kill()
                    p.wait()
                    return
                if time.monotonic() > until:
                    p.kill()
                    p.wait()
                    break
                time.sleep(.001)
            raise AssertionError(f"missed in-flight transaction: {args[0]}")

        run("init", repo)
        run("backup", repo, world)
        (repo / "vault.conf").write_text("compression=store\nworkers=1\n")
        payload = world / "random.bin"
        with payload.open("wb") as f:
            for _ in range(128):
                f.write(os.urandom(1 << 20))
        journal = repo / "vault.db-journal"
        def pack_bytes():
            return sum(p.stat().st_size for p in (repo / "packs").glob("*.avp"))

        start = pack_bytes()
        kill_when(["backup", repo, world], lambda: pack_bytes() > start + (8 << 20))
        assert len(run("list", repo).splitlines()) == 1
        run("verify", repo)
        run("restore", repo, "1", work / "first")
        assert (work / "first/level.dat").read_bytes() == keep
        assert not (work / "first/random.bin").exists()
        assert run("backup", repo, world) == "2"
        (world / "level.dat").write_bytes(b"third")
        assert run("backup", repo, world) == "3"
        kill_when(["delete-range", repo, "2", "3"], lambda: journal.exists() and journal.stat().st_size > 8192)
        assert len(run("list", repo).splitlines()) == 3
        run("verify", repo)
        run("restore", repo, "3", work / "last")
        for p in world.iterdir():
            with p.open("rb") as a, (work / "last" / p.name).open("rb") as b:
                assert hashlib.file_digest(a, "sha256").digest() == hashlib.file_digest(b, "sha256").digest()
        print("Killed backup and range deletion after disk writes. Recovery, retry, restore hashes and verification passed.")


if __name__ == "__main__":
    main()
