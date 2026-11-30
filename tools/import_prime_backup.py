#!/usr/bin/env python3
"""Import every Prime Backup v4 history entry into Anvil Vault, resumably."""

import argparse
import csv
from contextlib import closing, nullcontext
from datetime import datetime, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time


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


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def tree_metrics(root: Path) -> dict[str, int | float]:
    root = root.resolve(strict=True)
    started = time.perf_counter()
    files = directories = logical_bytes = symlinks = reparse_points = other_entries = 0

    def fail(error: OSError) -> None:
        raise error

    directories = 1
    for current, names, filenames in os.walk(root, topdown=True, followlinks=False, onerror=fail):
        base = Path(current)
        kept: list[str] = []
        for name in names:
            metadata = (base / name).lstat()
            mode = metadata.st_mode
            if stat.S_ISLNK(mode):
                symlinks += 1
            elif getattr(metadata, "st_file_attributes", 0) & getattr(
                stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400
            ):
                reparse_points += 1
            elif stat.S_ISDIR(mode):
                directories += 1
                kept.append(name)
            else:
                other_entries += 1
        names[:] = kept

        for name in filenames:
            metadata = (base / name).lstat()
            if stat.S_ISLNK(metadata.st_mode):
                symlinks += 1
            elif getattr(metadata, "st_file_attributes", 0) & getattr(
                stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400
            ):
                reparse_points += 1
            elif stat.S_ISREG(metadata.st_mode):
                files += 1
                logical_bytes += metadata.st_size
            else:
                other_entries += 1

    return {
        "file_count": files,
        "directory_count_including_root": directories,
        "logical_bytes": logical_bytes,
        "symlink_count": symlinks,
        "reparse_point_count": reparse_points,
        "other_entry_count": other_entries,
        "measurement_seconds": round(time.perf_counter() - started, 6),
    }


def report_paths(repo: Path, fingerprint: str, requested: Path | None) -> tuple[Path, Path]:
    if requested is None:
        json_path = repo.parent / f"{repo.name}_prime-import-{fingerprint[:12]}_report.json"
    else:
        json_path = requested.expanduser()
    json_path = json_path.resolve()
    if json_path.suffix.lower() != ".json":
        raise ValueError("--report-json must use a .json filename")
    return json_path, json_path.with_suffix(".csv")


def validate_report_paths(paths: tuple[Path, Path], source_root: Path, repo: Path) -> None:
    for path in paths:
        ensure_not_nested(path, source_root, "report output", "Prime Backup source")
        ensure_not_nested(path, repo, "report output", "Anvil Vault repository")


def ensure_not_nested(path: Path, root: Path, label: str, root_label: str) -> None:
    if path == root or path.is_relative_to(root):
        raise ValueError(f"{label} must not be inside the {root_label}")


def check_vault_format(repo: Path, conn: sqlite3.Connection) -> None:
    # 仅识别格式。目录校验和、已发布代次及卷边界仍由持锁的 Rust 后端验证。
    if (not (repo / "packs").is_dir()
            or conn.execute("PRAGMA application_id").fetchone() != (0x41564C54,)
            or conn.execute("PRAGMA user_version").fetchone() != (301,)):
        raise ValueError("destination must be a v3 Anvil Vault repository")
    with (repo / "CURRENT.avc").open("rb") as catalog:
        if catalog.read(8) != b"AVCAT3N1":
            raise ValueError("unsupported Anvil Vault catalog format")


def repository_metrics(repo: Path) -> dict[str, int | float]:
    database = repo / "vault.db"
    with closing(connect_readonly(database)) as conn:
        check_vault_format(repo, conn)
        snapshots = conn.execute("SELECT count(*) FROM snapshots").fetchone()[0]
        objects = conn.execute("SELECT count(*) FROM objects").fetchone()[0]
    result = tree_metrics(repo)
    result.update(
        {
            "snapshot_count": snapshots,
            "object_count": objects,
            "vault_database_bytes": database.stat().st_size,
            "pack_count": len(list((repo / "packs").glob("*.avp"))),
            "pack_bytes": sum(p.stat().st_size for p in (repo / "packs").glob("*.avp")),
        }
    )
    return result


def load_previous_report(
    path: Path, source: str, fingerprint: str, repo: Path
) -> dict[int, dict[str, object]]:
    if not path.exists():
        return {}
    try:
        previous = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ValueError(f"cannot read existing report {path}: {exc}") from exc
    if (
        previous.get("schema_version") not in (1, 2)
        or previous.get("source_root") != source
        or previous.get("source_database_sha256") != fingerprint
        or previous.get("repository_path") != str(repo)
    ):
        raise ValueError(f"existing report does not match this source and repository: {path}")
    return {
        int(row["prime_backup_id"]): row
        for row in previous.get("snapshots", [])
        if "prime_backup_id" in row
    }


def atomic_write_text(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", newline="", dir=path.parent,
            prefix=f".{path.name}.", suffix=".tmp", delete=False,
        ) as output:
            temporary = Path(output.name)
            output.write(content)
        os.replace(temporary, path)
    finally:
        if temporary is not None and temporary.exists():
            temporary.unlink()


def update_report_summary(report: dict[str, object]) -> None:
    # Pending rows may still hold measurements from an earlier run of this report.
    rows = [row for row in report["snapshots"] if row["status"] in ("imported", "resumed")]
    measured = [row for row in rows if isinstance(row.get("logical_bytes"), int)]
    history_bytes = sum(row["logical_bytes"] for row in measured)
    history_files = sum(row["file_count"] for row in measured)
    report["history"] = {
        "source_backup_count": report["run"]["source_backup_count"],
        "measured_snapshot_count": len(measured),
        "logical_file_count_sum": history_files,
        "logical_bytes_sum": history_bytes,
        "direct_import_mib_per_second": aggregate_mib_per_second(
            rows, "direct_import_seconds"
        ),
        "prime_storage_read_mib_per_second": aggregate_field_mib_per_second(
            rows, "source_storage_bytes_read", "direct_import_seconds"
        ),
        "prime_raw_bytes_decoded": sum(
            row.get("raw_bytes_decoded", 0) or 0 for row in rows
        ),
        "prime_blob_cache_hits": sum(row.get("blob_cache_hits", 0) or 0 for row in rows),
        "prime_chunk_cache_hits": sum(row.get("chunk_cache_hits", 0) or 0 for row in rows),
    }
    destination = report.get("destination")
    if destination:
        repository_bytes = destination["logical_bytes"]
        report["size_comparison"] = {
            "history_logical_bytes": history_bytes,
            "repository_logical_bytes": repository_bytes,
            "estimated_bytes_saved": history_bytes - repository_bytes,
            "repository_to_history_ratio": (
                round(repository_bytes / history_bytes, 6) if history_bytes else None
            ),
        }


def aggregate_mib_per_second(rows: list[dict[str, object]], seconds_field: str) -> float | None:
    timed = [
        row
        for row in rows
        if isinstance(row.get("logical_bytes"), int)
        and isinstance(row.get(seconds_field), (int, float))
        and row[seconds_field] > 0
    ]
    elapsed = sum(row[seconds_field] for row in timed)
    if not elapsed:
        return None
    return round(sum(row["logical_bytes"] for row in timed) / (1024 * 1024) / elapsed, 3)


def aggregate_field_mib_per_second(
    rows: list[dict[str, object]], bytes_field: str, seconds_field: str
) -> float | None:
    timed = [
        row
        for row in rows
        if isinstance(row.get(bytes_field), int)
        and isinstance(row.get(seconds_field), (int, float))
        and row[seconds_field] > 0
    ]
    elapsed = sum(row[seconds_field] for row in timed)
    if not elapsed:
        return None
    return round(sum(row[bytes_field] for row in timed) / (1024 * 1024) / elapsed, 3)


def mib_per_second(logical_bytes: int, seconds: float | None) -> float | None:
    if seconds is None or seconds <= 0:
        return None
    return round(logical_bytes / (1024 * 1024) / seconds, 3)


def write_reports(report: dict[str, object], paths: tuple[Path, Path]) -> None:
    json_path, csv_path = paths
    report["generated_at_utc"] = utc_now()
    update_report_summary(report)
    atomic_write_text(json_path, json.dumps(report, indent=2, ensure_ascii=False) + "\n")

    fields = [
        "prime_backup_id", "source_created", "snapshot_id", "status", "reachable_content_reverified",
        "file_count", "directory_count_including_root", "logical_bytes",
        "direct_import_seconds", "source_storage_bytes_read", "raw_bytes_decoded",
        "blob_cache_hits", "chunk_cache_hits", "unique_blobs_decoded",
        "unique_chunks_decoded", "direct_import_mib_per_second", "processing_seconds",
    ]
    buffer = io.StringIO(newline="")
    writer = csv.DictWriter(buffer, fieldnames=fields, extrasaction="ignore")
    writer.writeheader()
    for row in sorted(report["snapshots"], key=lambda item: item["prime_backup_id"]):
        writer.writerow(row)
    atomic_write_text(csv_path, buffer.getvalue())


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    bundled_vault = (
        Path(sys.executable).resolve().with_name("anvil-vault.exe")
        if getattr(sys, "frozen", False) and os.name == "nt"
        else None
    )
    parser.add_argument(
        "--vault",
        type=Path,
        default=bundled_vault,
        required=bundled_vault is None,
        help="Anvil Vault executable (defaults to the executable beside this importer)",
    )
    parser.add_argument("--repo", required=True, type=Path, help="initialized Anvil Vault repository")
    parser.add_argument("--source", required=True, type=Path, help="Prime Backup storage root or prime_backup.db")
    parser.add_argument(
        "--report-json",
        type=Path,
        help="JSON report path (CSV is written beside it; defaults beside the repository)",
    )
    parser.add_argument("--memory-mib", type=int, help="memory target in MiB for automatic worker and cache sizing (minimum 256)")
    parser.add_argument("--mca-cache-mib", type=int,
                        help="RAM budget in MiB for complete encoded region inputs (default: quarter of --memory-mib, otherwise 0)")
    args = parser.parse_args()
    if args.memory_mib is not None and args.memory_mib < 256:
        parser.error("--memory-mib must be at least 256")
    if args.mca_cache_mib is None:
        args.mca_cache_mib = (args.memory_mib or 0) // 4
    if args.memory_mib is not None and args.mca_cache_mib > args.memory_mib - 128:
        parser.error("leave at least 128 MiB for workers after --mca-cache-mib")
    if args.mca_cache_mib < 0:
        parser.error("--mca-cache-mib must be nonnegative")
    return args


def main(observer=None) -> int:
    started = time.perf_counter()
    args = parse_args()
    exe = args.vault.expanduser().resolve()
    if not exe.is_file():
        raise ValueError("--vault must name an existing Anvil Vault executable")

    source_root, source_db = database_path(args.source)
    repo = args.repo.resolve(strict=True)
    if repo == source_root or repo.is_relative_to(source_root) or source_root.is_relative_to(repo):
        raise ValueError("Prime Backup source and Anvil Vault repository must be disjoint")
    with closing(connect_readonly(repo / "vault.db")) as conn:
        check_vault_format(repo, conn)
    check_offline_database(source_db)
    source = str(source_root)
    initial_stamp = database_stamp(source_db)
    initial_fingerprint = fingerprint_database(source_db)
    backups = read_backups(source_db)
    source_inventory = tree_metrics(source_root)
    if database_stamp(source_db) != initial_stamp:
        raise ValueError("Prime Backup database changed during preflight")
    if fingerprint_database(source_db) != initial_fingerprint:
        raise ValueError("Prime Backup source database changed during preflight")

    paths = report_paths(repo, initial_fingerprint, args.report_json)
    validate_report_paths(paths, source_root, repo)
    previous_rows = load_previous_report(paths[0], source, initial_fingerprint, repo)

    run = {
        "started_at_utc": utc_now(),
        "finished_at_utc": None,
        "preflight_seconds": round(time.perf_counter() - started, 6),
        "direct_import_seconds": None,
        "elapsed_seconds": 0.0,
        "source_backup_count": len(backups),
        "memory_mib": args.memory_mib,
        "mca_cache_mib": args.mca_cache_mib,
        "imported_this_run": 0,
        "resumed_this_run": 0,
        "success": False,
    }
    report: dict[str, object] = {
        "schema_version": 2,
        "generated_at_utc": utc_now(),
        "source_root": source,
        "source_database": str(source_db),
        "source_database_sha256": initial_fingerprint,
        "repository_path": str(repo),
        "source_storage": source_inventory,
        "run": run,
        "snapshots": [],
    }
    report_rows: dict[int, dict[str, object]] = {}
    for backup_id, created in backups:
        row = dict(previous_rows.get(backup_id, {}))
        row.update({"prime_backup_id": backup_id, "source_created": created, "status": "pending"})
        row.setdefault("snapshot_id", None)
        for field in (
            "file_count", "directory_count_including_root", "logical_bytes",
            "direct_import_seconds", "source_storage_bytes_read", "raw_bytes_decoded",
            "blob_cache_hits", "chunk_cache_hits", "unique_blobs_decoded",
            "unique_chunks_decoded", "direct_import_mib_per_second",
            "prime_storage_read_mib_per_second", "processing_seconds",
        ):
            row.setdefault(field, None)
        row.pop("error", None)
        report_rows[backup_id] = row

    def observe(child, phase):
        return nullcontext() if observer is None else observer(child, phase, run, paths[0])

    run["phase"] = "import"
    failed = True

    def save_partial_report() -> None:
        report["snapshots"] = list(report_rows.values())
        run["elapsed_seconds"] = round(time.perf_counter() - started, 6)
        write_reports(report, paths)

    try:
        save_partial_report()
        command = [
            str(exe),
            "prime-import-db",
            str(repo),
            str(source_root),
            initial_fingerprint,
        ]
        memory_args = ["--memory-mib", str(args.memory_mib)] if args.memory_mib is not None else []
        command.extend(memory_args)
        if args.mca_cache_mib or memory_args:
            command.extend(["--mca-cache-mib", str(args.mca_cache_mib)])
        import_started = time.perf_counter()
        output_tail: list[str] = []
        process = subprocess.Popen(
            command,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
        )
        with observe(process, "import"):
            if process.stdout is None:
                raise RuntimeError("could not read direct-import progress")
            try:
                for line in process.stdout:
                    output_tail.append(line)
                    if len(output_tail) > 100:
                        del output_tail[: len(output_tail) - 100]
                    if sum(map(len, output_tail)) > 128 << 10:
                        output_tail = output_tail[-50:]
                    if line.startswith("ANVIL_PRIME\t"):
                        try:
                            event = json.loads(line.split("\t", 1)[1])
                        except json.JSONDecodeError as exc:
                            raise RuntimeError(f"invalid direct-import progress event: {exc}") from exc
                        backup_id = int(event["source_id"])
                        row = report_rows[backup_id]
                        row.update(
                            {
                                "snapshot_id": event.get("snapshot_id"),
                                "status": event["status"],
                                "reachable_content_reverified": event["reachable_content_reverified"],
                            }
                        )
                        if event["status"] == "imported":
                            seconds = round(float(event["processing_seconds"]), 6)
                            logical_bytes = int(event["logical_bytes"])
                            storage_bytes = int(event["source_storage_bytes_read"])
                            row.update(
                                {
                                    "file_count": event["file_count"],
                                    "directory_count_including_root": event[
                                        "directory_count_including_root"
                                    ],
                                    "logical_bytes": logical_bytes,
                                    "direct_import_seconds": seconds,
                                    "source_storage_bytes_read": storage_bytes,
                                    "raw_bytes_decoded": event["raw_bytes_decoded"],
                                    "blob_cache_hits": event["blob_cache_hits"],
                                    "chunk_cache_hits": event["chunk_cache_hits"],
                                    "unique_blobs_decoded": event["unique_blobs_decoded"],
                                    "unique_chunks_decoded": event["unique_chunks_decoded"],
                                    "direct_import_mib_per_second": mib_per_second(
                                        logical_bytes, seconds
                                    ),
                                    "prime_storage_read_mib_per_second": mib_per_second(
                                        storage_bytes, seconds
                                    ),
                                    "processing_seconds": seconds,
                                }
                            )
                            if "encoding_profile" in event:
                                row["encoding_profile"] = event["encoding_profile"]
                            run["imported_this_run"] += 1
                            print(
                                f"[{event['index']}/{event['total']}] Imported Prime #{backup_id} "
                                f"-> snapshot {event['snapshot_id']}",
                                flush=True,
                            )
                        else:
                            run["resumed_this_run"] += 1
                            print(
                                f"[{event['index']}/{event['total']}] Prime #{backup_id} "
                                f"already published as snapshot {event['snapshot_id']}",
                                flush=True,
                            )
                        save_partial_report()
                    elif line.strip():
                        print(line.rstrip(), flush=True)
            finally:
                process.stdout.close()
            return_code = process.wait()
        run["direct_import_seconds"] = round(time.perf_counter() - import_started, 6)
        if return_code:
            details = "".join(output_tail).strip()
            failed_rows = [row for row in report_rows.values() if row["status"] == "pending"]
            if failed_rows:
                failed_row = failed_rows[0]
                failed_row["status"] = "failed"
                failed_row["error"] = details or f"Anvil Vault exited with code {return_code}"
                failed_row["processing_seconds"] = run["direct_import_seconds"]
            raise RuntimeError(
                f"direct Prime Backup database import failed (exit {return_code}):\n{details}"
            )

        run["phase"] = "source_fingerprint"
        save_partial_report()
        print("All snapshots committed. Checking Prime database fingerprint...", flush=True)
        ensure_database_stamp(source_db, initial_stamp)
        if fingerprint_database(source_db) != initial_fingerprint:
            raise ValueError("Prime Backup source database changed during import")
        verification_started = time.perf_counter()
        run["phase"] = "verify"
        save_partial_report()
        print("Starting full Vault verification...", flush=True)
        with subprocess.Popen(
            [str(exe), "verify", str(repo), *memory_args], stdout=subprocess.PIPE, text=True,
            env={**os.environ, "ANVIL_VERIFY_PROGRESS": "1"},
        ) as verifier, observe(verifier, "verify"):
            output, _ = verifier.communicate()
            if verifier.returncode:
                raise RuntimeError(f"Vault verification failed (exit {verifier.returncode})")
            verification = output.strip()
        run["verification_seconds"] = round(
            time.perf_counter() - verification_started, 6
        )
        run["verification"] = verification
        run["success"] = True
        run["phase"] = "done"
        failed = False
        print(
            f"Done: {run['imported_this_run']} imported, "
            f"{run['resumed_this_run']} resumed; {verification}.",
            flush=True,
        )
        return 0
    finally:
        active_error = sys.exc_info()[1]
        if active_error is not None:
            run["error"] = str(active_error)
        run["finished_at_utc"] = utc_now()
        run["elapsed_seconds"] = round(time.perf_counter() - started, 6)
        try:
            report["destination"] = repository_metrics(repo)
        except (OSError, sqlite3.Error, ValueError) as exc:
            report["destination_measurement_error"] = str(exc)
        try:
            save_partial_report()
            print(f"JSON report: {paths[0]}", flush=True)
            print(f"CSV report:  {paths[1]}", flush=True)
        except OSError as exc:
            if not failed:
                raise
            print(f"Could not save import report: {exc}", file=sys.stderr)


def cli(observer=None):
    try:
        raise SystemExit(main(observer))
    except (OSError, ValueError, RuntimeError, sqlite3.Error, subprocess.CalledProcessError) as exc:
        print(f"Prime Backup import failed: {exc}", file=sys.stderr)
        raise SystemExit(1)


if __name__ == "__main__":
    cli()
