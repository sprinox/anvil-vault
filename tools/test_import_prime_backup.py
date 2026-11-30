from contextlib import closing
import csv
import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from import_prime_backup import (
    check_offline_database,
    fingerprint_database,
    read_backups,
    repository_metrics,
)


def importer_command(root: Path, vault: Path) -> tuple[list[str], list[str]]:
    packaged = os.environ.get("ANVIL_IMPORTER_EXE")
    if not packaged:
        return (
            [sys.executable, str(Path(__file__).with_name("import_prime_backup.py"))],
            ["--vault", str(vault)],
        )
    executable = Path(packaged).resolve()
    local_importer = root / executable.name
    shutil.copy2(executable, local_importer)
    shutil.copy2(vault, root / "anvil-vault.exe")
    return [str(local_importer)], []


class PrimeBackupInventoryTests(unittest.TestCase):
    def test_metrics_rejects_old_vault_even_with_v3_filenames(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "packs").mkdir()
            (repo / "CURRENT.avc").write_bytes(b"AVCAT3N1")
            index = repo / "vault.db"
            for version in (1, 2, 3):
                with closing(sqlite3.connect(index)) as db:
                    db.execute("PRAGMA application_id=0x41564c54")
                    db.execute(f"PRAGMA user_version={version}")
                before = index.read_bytes()
                with self.assertRaisesRegex(ValueError, "v3 Anvil Vault"):
                    repository_metrics(repo)
                self.assertEqual(index.read_bytes(), before)

    def make_db(self, root: Path) -> Path:
        root.mkdir(parents=True, exist_ok=True)
        (root / "blobs").mkdir(exist_ok=True)
        (root / "packs").mkdir(exist_ok=True)
        db = root / "prime_backup.db"
        with closing(sqlite3.connect(db)) as conn:
            conn.executescript(
                "CREATE TABLE db_meta(magic INTEGER PRIMARY KEY,version INTEGER,hash_method TEXT);"
                "INSERT INTO db_meta VALUES(0,4,'sha256');"
                "CREATE TABLE backup(id INTEGER PRIMARY KEY,timestamp INTEGER,timestamp_ns_part INTEGER,"
                "fileset_id_base INTEGER,fileset_id_delta INTEGER,file_count INTEGER,file_raw_size_sum INTEGER);"
                "CREATE TABLE fileset(id INTEGER PRIMARY KEY,base_id INTEGER);"
                "CREATE TABLE file(fileset_id INTEGER,path TEXT,role INTEGER,mode INTEGER,content BLOB,"
                "blob_id INTEGER,blob_storage_method INTEGER,blob_hash BLOB,blob_compress TEXT,"
                "blob_raw_size INTEGER,blob_stored_size INTEGER,PRIMARY KEY(fileset_id,path));"
                "CREATE TABLE blob(id INTEGER PRIMARY KEY,storage_method INTEGER,hash BLOB,compress TEXT,"
                "raw_size INTEGER,stored_size INTEGER);"
                "CREATE TABLE chunk(id INTEGER PRIMARY KEY,hash BLOB,compress TEXT,raw_size INTEGER,"
                "stored_size INTEGER,pack_id INTEGER,pack_offset INTEGER);"
                "CREATE TABLE chunk_group(id INTEGER PRIMARY KEY);"
                "CREATE TABLE chunk_group_chunk_binding(chunk_group_id INTEGER,chunk_offset INTEGER,chunk_id INTEGER);"
                "CREATE TABLE blob_chunk_group_binding(blob_id INTEGER,chunk_group_offset INTEGER,chunk_group_id INTEGER);"
            )

            def digest(data):
                return hashlib.sha256(data).digest()

            def add_direct(blob_id, data):
                value = digest(data)
                path = root / "blobs" / value.hex()[:2] / value.hex()
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
                conn.execute("INSERT INTO blob VALUES(?,1,?,'plain',?,?)", (blob_id, value, len(data), len(data)))
                return blob_id, value, len(data)

            alpha, bravo = add_direct(1, b"alpha"), add_direct(3, b"bravo")
            first, second, third = b"chunk-one", b"chunk-two", b"chunk-three"
            packed = {1: [(1, first), (2, second)], 2: [(3, third)]}
            chunk_id = {}
            for pack_id, entries in packed.items():
                name = hashlib.sha256(f"PBPK_{pack_id}".encode()).hexdigest()
                pack = root / "packs" / name[:2] / name
                pack.parent.mkdir(exist_ok=True)
                offset = 0
                with pack.open("wb") as output:
                    for identifier, data in entries:
                        value = digest(data)
                        chunk_id[data] = identifier
                        output.write(data)
                        conn.execute("INSERT INTO chunk VALUES(?,?,'plain',?,?,?,?)",
                                     (identifier, value, len(data), len(data), pack_id, offset))
                        offset += len(data)

            def add_chunked(blob_id, group_id, parts):
                content = b"".join(parts)
                value = digest(content)
                conn.execute("INSERT INTO blob VALUES(?,2,?,'plain',?,?)",
                             (blob_id, value, len(content), len(content)))
                conn.execute("INSERT INTO chunk_group VALUES(?)", (group_id,))
                offset = 0
                for part in parts:
                    conn.execute("INSERT INTO chunk_group_chunk_binding VALUES(?,?,?)",
                                 (group_id, offset, chunk_id[part]))
                    offset += len(part)
                conn.execute("INSERT INTO blob_chunk_group_binding VALUES(?,0,?)", (blob_id, group_id))
                return blob_id, value, len(content)

            chunked_a = add_chunked(2, 10, [first, second])
            chunked_b = add_chunked(4, 11, [first, third])
            conn.executemany("INSERT INTO fileset VALUES(?,?)", [(1, 0), (2, 1), (3, 1)])
            conn.executemany("INSERT INTO backup VALUES(?,?,0,1,?,3,?)", [
                (2, 100, 2, 23), (9, 101, 3, 25),
            ])

            def add_file(fileset_id, path, role, mode, blob=None):
                values = (None, None, None, None, None, None, None) if blob is None else (
                    None, blob[0], 1 if blob[0] in (1, 3) else 2,
                    blob[1], "plain", blob[2], blob[2]
                )
                conn.execute("INSERT INTO file VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                             (fileset_id, path, role, mode, *values))

            add_file(1, "world", 1, 0o40777)
            add_file(1, "world/a.txt", 1, 0o100666, alpha)
            add_file(1, "world/b.bin", 1, 0o100666, chunked_a)
            add_file(3, "world/a.txt", 2, 0o100666, bravo)
            add_file(3, "world/b.bin", 2, 0o100666, chunked_b)
            conn.commit()
        return db

    @unittest.skipUnless(os.environ.get("ANVIL_VAULT_EXE"), "set ANVIL_VAULT_EXE for CLI integration")
    def test_directory_depth_at_publication(self):
        exe = Path(os.environ['ANVIL_VAULT_EXE']).resolve()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source, repo = root / 'prime', root / 'repo'
            db = self.make_db(source)
            deepest = '/'.join(['a'] * 128)
            with closing(sqlite3.connect(db)) as conn:
                conn.execute('DELETE FROM file')
                conn.execute('UPDATE backup SET file_count=129,file_raw_size_sum=5')
                conn.execute('UPDATE backup SET file_count=130 WHERE id=9')
                digest = hashlib.sha256(b'alpha').digest()
                conn.execute("INSERT INTO file VALUES(1,?,1,33188,NULL,1,1,?,'plain',5,5)",
                             (deepest + '/note', digest))
                conn.execute('INSERT INTO file(fileset_id,path,role,mode) VALUES(3,?,3,16877)',
                             (deepest + '/extra',))
                conn.commit()

            def cli(cmd, *tail, ok=True):
                result = subprocess.run([exe, cmd, repo, *tail], capture_output=True,
                                        encoding='utf-8', timeout=30)
                self.assertEqual(result.returncode == 0, ok, (cmd, result.stdout, result.stderr))
                return result

            cli('init')
            error = cli('prime-import-db', source, fingerprint_database(db), ok=False).stderr
            self.assertIn('Prime Backup #9', error)
            self.assertIn(deepest + '/extra', error)
            self.assertEqual(len(cli('list').stdout.splitlines()), 1)
            cli('verify')
            out = root / 'out'
            cli('restore', '1', out, '--durable')
            self.assertEqual((out / deepest / 'note').read_bytes(), b'alpha')
            cli('backup', out, '--strict')
            (out / deepest / 'extra').mkdir()
            cli('backup', out, '--strict', ok=False)
            self.assertEqual(len(cli('list').stdout.splitlines()), 2)

    @unittest.skipUnless(os.environ.get("ANVIL_VAULT_EXE"), "set ANVIL_VAULT_EXE for CLI integration")
    def test_large_packed_region_matches_native_after_resume(self):
        import gzip
        import random
        from check_prime_layout import tree_digest

        exe = Path(os.environ["ANVIL_VAULT_EXE"]).resolve()
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "prime"
            db = self.make_db(source)
            # A compressible filler enables the same whole-region memory tier as a real world.
            filler_size = 274 << 20
            filler = root / "padding"
            with filler.open("wb") as handle:
                handle.truncate(filler_size)
            with filler.open("rb") as handle:
                filler_hash = hashlib.file_digest(handle, "sha256").digest()
                blob_path = source / "blobs" / filler_hash.hex()[:2] / filler_hash.hex()
                blob_path.parent.mkdir(exist_ok=True)
                handle.seek(0)
                with gzip.open(blob_path, "wb", compresslevel=1) as compressed:
                    shutil.copyfileobj(handle, compressed)
            compressed_size = blob_path.stat().st_size
            header = bytearray(8192)
            header[0:4] = (513).to_bytes(4, "big")  # first chunk at sector 2
            first = bytes(header) + bytes.fromhex("0000000603") + b"chunk" + random.Random(17).randbytes(1300000)
            revisions = [first, first[:-1] + bytes([first[-1] ^ 1])]
            pack_paths = []
            with closing(sqlite3.connect(db)) as conn:
                conn.execute("INSERT INTO blob VALUES(10,1,?,'gzip',?,?)", (filler_hash, filler_size, compressed_size))
                conn.execute("INSERT INTO file VALUES(1,'world/filler',1,33188,NULL,10,1,?,'gzip',?,?)",
                             (filler_hash, filler_size, compressed_size))
                for i, raw in enumerate(revisions):
                    bid = 20 + i
                    digest = hashlib.sha256(raw).digest()
                    conn.execute("INSERT INTO blob VALUES(?,2,?,'plain',?,?)", (bid,digest,len(raw),len(raw)))
                    conn.execute("INSERT INTO file VALUES(?,'world/r.0.0.mca',?,33188,NULL,?,2,?,'plain',?,?)",
                                 (1 if i == 0 else 3, 1 if i == 0 else 2,bid,digest,len(raw),len(raw)))
                    conn.execute("INSERT INTO blob_chunk_group_binding VALUES(?,0,?)", (bid,bid))
                    conn.execute("INSERT INTO chunk_group VALUES(?)", (bid,))
                    offset = 0
                    for j, part in enumerate((raw[:1100003], raw[1100003:])):
                        cid = 100 + i * 2 + j
                        key = hashlib.sha256(f"PBPK_{cid}".encode()).hexdigest()
                        pack = source / "packs" / key[:2] / key
                        pack.parent.mkdir(exist_ok=True)
                        pack.write_bytes(part)
                        pack_paths.append(pack)
                        conn.execute("INSERT INTO chunk VALUES(?,?,'plain',?,?,?,0)",
                                     (cid,hashlib.sha256(part).digest(),len(part),len(part),cid))
                        conn.execute("INSERT INTO chunk_group_chunk_binding VALUES(?,?,?)", (bid,offset,cid))
                        offset += len(part)
                conn.execute("UPDATE backup SET file_count=file_count+2,file_raw_size_sum=file_raw_size_sum+?", (filler_size+len(first),))
                conn.commit()

            def run(*args, ok=True):
                return subprocess.run([exe, *args], check=ok, capture_output=True, text=True)

            imported, native = root / "imported", root / "native"
            run("init", imported)
            run("init", native)
            # Fail on the second version after its large segment, then resume without redoing v1.
            original = pack_paths[-1].read_bytes()
            pack_paths[-1].write_bytes(bytes(len(original)))
            command = ("prime-import-db", imported, source, fingerprint_database(db))
            self.assertNotEqual(run(*command, ok=False).returncode, 0)
            pack_paths[-1].write_bytes(original)
            self.assertIn('"status":"resumed"', run(*command).stdout)
            for i, raw in enumerate(revisions):
                folder = root / str(i)
                world = folder / "world"
                world.mkdir(parents=True)
                os.link(filler, world / "filler")
                (world / "r.0.0.mca").write_bytes(raw)
                (world / "a.txt").write_bytes([b"alpha", b"bravo"][i])
                (world / "b.bin").write_bytes([b"chunk-onechunk-two", b"chunk-onechunk-three"][i])
                run("backup", native, folder)
                with tempfile.TemporaryDirectory(dir=root) as out:
                    restored = Path(out) / "worlds"
                    run("restore", imported, str(i + 1), restored)
                    self.assertEqual(tree_digest(folder), tree_digest(restored))
            def encoded(repo):
                with closing(sqlite3.connect(repo / "vault.db")) as conn:
                    self.assertGreater(conn.execute("SELECT count(*) FROM frames WHERE codec IN (11,12)").fetchone()[0], 0)
                    return list(conn.execute("SELECT key,seal FROM objects JOIN frames USING(id) ORDER BY key"))
            self.assertEqual(encoded(imported), encoded(native))
            run("verify", imported)

    def test_enumerates_all_ids_in_ascending_order_and_reads_only(self):
        with tempfile.TemporaryDirectory() as temp:
            db = self.make_db(Path(temp))
            before = db.read_bytes()
            self.assertEqual(read_backups(db), [(2, 100), (9, 101)])
            self.assertEqual(db.read_bytes(), before)

    def test_rejects_non_v4_database(self):
        with tempfile.TemporaryDirectory() as temp:
            db = self.make_db(Path(temp))
            with closing(sqlite3.connect(db)) as conn:
                conn.execute("UPDATE db_meta SET version=3")
                conn.commit()
            with self.assertRaisesRegex(ValueError, "schema v4"):
                read_backups(db)

    def test_rejects_wal_sidecar(self):
        with tempfile.TemporaryDirectory() as temp:
            db = self.make_db(Path(temp))
            Path(str(db) + "-wal").touch()
            with self.assertRaisesRegex(ValueError, "sidecar exists"):
                check_offline_database(db)

    def test_fingerprint_changes_when_database_changes(self):
        with tempfile.TemporaryDirectory() as temp:
            db = self.make_db(Path(temp))
            first = fingerprint_database(db)
            with closing(sqlite3.connect(db)) as conn:
                conn.execute("UPDATE backup SET timestamp=102 WHERE id=2")
                conn.commit()
            self.assertNotEqual(fingerprint_database(db), first)

    @unittest.skipUnless(os.environ.get("ANVIL_VAULT_EXE"), "set ANVIL_VAULT_EXE for CLI integration")
    def test_full_import_restore_and_rerun_without_prime_cli(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "prime"
            db = self.make_db(source)
            repo = root / "vault"
            exe = Path(os.environ["ANVIL_VAULT_EXE"]).resolve()
            subprocess.run([exe, "init", repo], check=True, capture_output=True, text=True)
            tuning = dict(zstd_level=3, zstd_region_level=7, lzma2_preset=2, lzma2_region_preset=4)
            with (repo / "vault.conf").open("a", encoding="utf8") as f:
                f.writelines(f"{k}={v}\n" for k, v in tuning.items())
            original = db.read_bytes()
            command_prefix, vault_args = importer_command(root, exe)
            command = [
                *command_prefix,
                *vault_args,
                "--repo",
                str(repo),
                "--source",
                str(source),
                "--report-json",
                str(root / "report.json"),
                "--memory-mib", "512", "--mca-cache-mib", "8",
            ]
            subprocess.run(command, check=True, capture_output=True, text=True, env={**os.environ, "ANVIL_STATS": "1"})
            subprocess.run(command, check=True, capture_output=True, text=True)

            with closing(sqlite3.connect(repo / "vault.db")) as vault:
                snapshots = vault.execute(
                    "SELECT id,created FROM snapshots ORDER BY id"
                ).fetchall()
                self.assertEqual(vault.execute(
                    "SELECT name FROM sqlite_schema WHERE name GLOB 'prime_import*'"
                ).fetchall(), [])
            self.assertEqual(snapshots, [(1, 100), (2, 101)])
            self.assertEqual(db.read_bytes(), original)

            restored = root / "restored"
            subprocess.run([exe, "restore", repo, "1", restored], check=True, capture_output=True, text=True)
            self.assertEqual((restored / "world" / "a.txt").read_bytes(), b"alpha")
            self.assertEqual((restored / "world" / "b.bin").read_bytes(), b"chunk-onechunk-two")

            report_path = root / "report.json"
            report = json.loads(report_path.read_text(encoding="utf-8"))
            self.assertEqual([(r["prime_backup_id"], r["snapshot_id"]) for r in report["snapshots"]], [(2, 1), (9, 2)])
            self.assertTrue(report_path.with_suffix(".csv").is_file())
            self.assertEqual(report["source_storage"]["file_count"], 5)
            self.assertEqual(report["history"]["measured_snapshot_count"], 2)
            self.assertEqual(report["history"]["logical_file_count_sum"], 4)
            self.assertEqual(report["history"]["logical_bytes_sum"], 48)
            self.assertGreater(report["history"]["prime_chunk_cache_hits"], 0)
            self.assertIsNotNone(report["history"]["direct_import_mib_per_second"])
            self.assertEqual(report["destination"]["snapshot_count"], 2)
            self.assertEqual(report["run"]["memory_mib"], 512)
            self.assertEqual(report["run"]["mca_cache_mib"], 8)
            self.assertEqual(report["run"]["imported_this_run"], 0)
            self.assertEqual(report["run"]["resumed_this_run"], 2)
            self.assertTrue(report["run"]["success"])
            self.assertTrue(all(row["reachable_content_reverified"] is False for row in report["snapshots"]))
            profile = report["snapshots"][0]["encoding_profile"]
            self.assertGreaterEqual(profile["available_cores"], 1)
            self.assertLessEqual(profile["block_workers"], profile["available_cores"])
            self.assertEqual({key: profile[key] for key in tuning}, tuning)
            self.assertEqual(profile["pack_file_opens"], 1)
            self.assertGreater(profile["commit_us"], 0)
            for field in ("pb_fileset_us", "pb_input_us", "region_wait_us", "pack_write_us"):
                self.assertGreaterEqual(profile[field], 0)
            self.assertEqual(profile["parent_cached_layers"], 0)
            self.assertEqual(profile["region_workers"], 0)
            self.assertEqual(
                [row["status"] for row in report["snapshots"]],
                ["resumed", "resumed"],
            )
            self.assertTrue(
                all(isinstance(row["direct_import_seconds"], (int, float)) for row in report["snapshots"])
            )
            self.assertTrue(
                all(
                    isinstance(row["direct_import_mib_per_second"], (int, float))
                    for row in report["snapshots"]
                )
            )
            with report_path.with_suffix(".csv").open(encoding="utf-8", newline="") as report_file:
                self.assertEqual([row["reachable_content_reverified"] for row in csv.DictReader(report_file)],
                                 ["False", "False"])

            # 模拟把仓库单独交给另一台机器：不带 PB、报告、断点或 SQLite 索引。
            detached = root / "native-only"
            shutil.copytree(repo, detached, ignore=shutil.ignore_patterns("vault.db"))
            source.rename(root / "offline-pb")
            (root / "vault.prime-import-state").unlink()
            def native(*args):
                return subprocess.run([exe, args[0], detached, *args[1:]], check=True, capture_output=True)
            native("rebuild-index")
            native("verify")
            native("restore", "2", root / "independent-restore")
            self.assertEqual((root / "independent-restore/world/a.txt").read_bytes(), b"bravo")
            native("delete", "1")
            native("compact")
            self.assertEqual(native("backup", restored).stdout.strip(), b"3")
            native("verify")


    @unittest.skipUnless(os.environ.get("ANVIL_VAULT_EXE"), "set ANVIL_VAULT_EXE for CLI integration")
    def test_missing_pack_writes_partial_report_and_preserves_prior_snapshot(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "prime"
            self.make_db(source)
            pack_name = hashlib.sha256(b"PBPK_2").hexdigest()
            (source / "packs" / pack_name[:2] / pack_name).unlink()
            repo = root / "vault"
            exe = Path(os.environ["ANVIL_VAULT_EXE"]).resolve()
            subprocess.run([exe, "init", repo], check=True, capture_output=True, text=True)
            report_path = root / "failed-report.json"
            command_prefix, vault_args = importer_command(root, exe)
            result = subprocess.run(
                [
                    *command_prefix,
                    *vault_args,
                    "--repo",
                    str(repo),
                    "--source",
                    str(source),
                    "--report-json",
                    str(report_path),
                ],
                capture_output=True,
                text=True,
            )

            self.assertEqual(result.returncode, 1)
            report = json.loads(report_path.read_text(encoding="utf-8"))
            self.assertFalse(report["run"]["success"])
            self.assertEqual(
                [row["status"] for row in report["snapshots"]],
                ["imported", "failed"],
            )
            self.assertIs(report["snapshots"][0]["reachable_content_reverified"], False)
            self.assertIn("Prime pack missing", report["snapshots"][1]["error"])
            with closing(sqlite3.connect(repo / "vault.db")) as vault:
                self.assertEqual(vault.execute("SELECT count(*) FROM snapshots").fetchone()[0], 1)
            self.assertTrue(report_path.with_suffix(".csv").is_file())


if __name__ == "__main__":
    unittest.main()
