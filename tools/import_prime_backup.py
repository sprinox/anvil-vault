#!/usr/bin/env python3
"""Import every Prime Backup v4 history entry into Anvil Vault, resumably."""

import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


DB_NAME = "prime_backup.db"


def database_path(source: Path) -> tuple[Path, Path]:
    root = source.resolve()
    if root.is_file():
        if root.name != DB_NAME:
            raise ValueError(f"expected {DB_NAME}, got {root}")
        root = root.parent
    db = root / DB_NAME
    if not db.is_file():
        raise ValueError(f"Prime Backup database not found: {db}")
    return root, db


def check_offline_database(db: Path) -> None:
    for suffix in ("-wal", "-journal"):
        sidecar = Path(str(db) + suffix)
        if sidecar.exists():
            raise ValueError(
                f"SQLite sidecar exists: {sidecar}; stop Prime Backup and checkpoint/close it first"
            )


def fingerprint_database(db: Path) -> str:
    check_offline_database(db)
    digest = hashlib.sha256(b"Anvil Vault Prime Backup source DB v4\0")
    with db.open("rb") as src:
        while block := src.read(4 << 20):
            digest.update(block)
    return digest.hexdigest()


def database_stamp(db: Path) -> tuple[int, int]:
    check_offline_database(db)
    stat = db.stat()
    return stat.st_size, stat.st_mtime_ns


def ensure_database_stamp(db: Path, expected: tuple[int, int]) -> None:
    if database_stamp(db) != expected:
        raise ValueError("Prime Backup source database changed during import")


def connect_readonly(db: Path) -> sqlite3.Connection:
    uri = db.as_uri() + "?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=30)
    conn.execute("PRAGMA query_only=ON")
    return conn


def read_backups(db: Path) -> list[tuple[int, int]]:
    with closing(connect_readonly(db)) as conn:
        result = conn.execute("PRAGMA integrity_check").fetchone()
        if result != ("ok",):
            raise ValueError(f"Prime Backup database integrity check failed: {result}")
        meta = conn.execute(
            "SELECT magic,version FROM db_meta WHERE magic=0"
        ).fetchone()
        if meta is None:
            raise ValueError("Prime Backup db_meta row is missing")
        if meta[1] != 4:
            raise ValueError(
                f"Prime Backup schema v4 is required; found v{meta[1]}. "
                "Do not migrate the source database for this import."
            )
        rows = conn.execute(
            "SELECT id,timestamp,timestamp_ns_part FROM backup ORDER BY id"
        ).fetchall()

    backups: list[tuple[int, int]] = []
    for backup_id, created, ns_part in rows:
        if backup_id <= 0 or not 0 <= ns_part < 1_000_000_000:
            raise ValueError(f"invalid Prime Backup metadata for ID {backup_id}")
        backups.append((backup_id, created))
    return backups


def copy_database(source: Path, target: Path) -> None:
    with closing(connect_readonly(source)) as src, closing(sqlite3.connect(target)) as dst:
        src.backup(dst, pages=1024, sleep=0.01)
        result = dst.execute("PRAGMA integrity_check").fetchone()
        if result != ("ok",):
            raise ValueError(f"copied Prime Backup database failed integrity check: {result}")


def run_vault(exe: Path, *args: object) -> str:
    result = subprocess.run(
        [str(exe), *(str(arg) for arg in args)],
        check=True,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return result.stdout.strip()


def tail_log(log: tempfile._TemporaryFileWrapper) -> str:
    log.flush()
    log.seek(max(0, os.fstat(log.fileno()).st_size - (128 << 10)))
    return log.read().decode("utf-8", errors="replace")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vault", required=True, type=Path, help="Anvil Vault executable")
    parser.add_argument("--repo", required=True, type=Path, help="initialized Anvil Vault repository")
    parser.add_argument("--source", required=True, type=Path, help="Prime Backup storage root or prime_backup.db")
    parser.add_argument("--prime-backup", required=True, type=Path, help="PrimeBackup.pyz or compatible CLI script")
    parser.add_argument("--python", default=sys.executable, help="Python interpreter for PrimeBackup.pyz")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    exe = args.vault.resolve()
    prime_cli = args.prime_backup.resolve()
    if not exe.is_file() or not prime_cli.is_file():
        raise ValueError("--vault and --prime-backup must name existing files")

    source_root, source_db = database_path(args.source)
    repo = args.repo.resolve(strict=True)
    if repo == source_root or repo.is_relative_to(source_root) or source_root.is_relative_to(repo):
        raise ValueError("Prime Backup source and Anvil Vault repository must be disjoint")
    check_offline_database(source_db)
    source = str(source_root)
    initial_stamp = database_stamp(source_db)
    initial_fingerprint = fingerprint_database(source_db)
    backups = read_backups(source_db)
    if database_stamp(source_db) != initial_stamp:
        raise ValueError("Prime Backup database changed during preflight")

    imported = skipped = 0
    with tempfile.TemporaryDirectory(prefix="anvil-prime-import-") as temp_name:
        work = Path(temp_name).resolve()
        if (
            work == source_root
            or work.is_relative_to(source_root)
            or source_root.is_relative_to(work)
            or work == repo
            or work.is_relative_to(repo)
            or repo.is_relative_to(work)
        ):
            raise ValueError("temporary import directory overlaps a source or repository")
        copied_root = work / "prime-db"
        copied_root.mkdir()
        copied_db = copied_root / DB_NAME
        copy_database(source_db, copied_db)
        ensure_database_stamp(source_db, initial_stamp)
        config = work / "prime-config.json"
        config.write_text(
            json.dumps({"storage_root": str(source_root)}, ensure_ascii=False),
            encoding="utf-8",
        )

        for index, (backup_id, created) in enumerate(backups, start=1):
            status = run_vault(
                exe,
                "prime-import-status",
                args.repo.resolve(),
                source,
                initial_fingerprint,
                backup_id,
                created,
            )
            if status != "missing":
                skipped += 1
                print(
                    f"[{index}/{len(backups)}] Prime #{backup_id} already maps to snapshot {status}",
                    flush=True,
                )
                continue

            with tempfile.TemporaryDirectory(dir=work, prefix=f"backup-{backup_id}-") as stage_name:
                stage = Path(stage_name) / "world"
                with tempfile.TemporaryFile(mode="w+b") as log:
                    cmd = [
                        args.python,
                        str(prime_cli),
                        "-d",
                        str(copied_root),
                        "-c",
                        str(config),
                        "extract",
                        str(backup_id),
                        ".",
                        "-r",
                        "-o",
                        str(stage),
                    ]
                    proc = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT)
                    if proc.returncode:
                        raise RuntimeError(
                            f"Prime Backup extraction failed for #{backup_id} "
                            f"(exit {proc.returncode}):\n{tail_log(log)}"
                        )

                snapshot = run_vault(
                    exe,
                    "prime-import",
                    args.repo.resolve(),
                    stage,
                    created,
                    source,
                    initial_fingerprint,
                    backup_id,
                )
                imported += 1
                print(
                    f"[{index}/{len(backups)}] Imported Prime #{backup_id} -> snapshot {snapshot}",
                    flush=True,
                )

            ensure_database_stamp(source_db, initial_stamp)

    ensure_database_stamp(source_db, initial_stamp)
    if fingerprint_database(source_db) != initial_fingerprint:
        raise ValueError("Prime Backup source database changed during import")
    verification = run_vault(exe, "verify", args.repo.resolve())
    print(
        f"Done: {imported} imported, {skipped} resumed; {verification}.",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, RuntimeError, sqlite3.Error, subprocess.CalledProcessError) as exc:
        print(f"Prime Backup import failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
