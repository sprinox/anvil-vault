from contextlib import closing
import os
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
)


class PrimeBackupInventoryTests(unittest.TestCase):
    def make_db(self, root: Path) -> Path:
        db = root / "prime_backup.db"
        with closing(sqlite3.connect(db)) as conn:
            conn.execute("CREATE TABLE db_meta(magic INTEGER PRIMARY KEY, version INTEGER)")
            conn.execute("INSERT INTO db_meta VALUES(0,4)")
            conn.execute(
                "CREATE TABLE backup(id INTEGER PRIMARY KEY, timestamp INTEGER, timestamp_ns_part INTEGER)"
            )
            conn.executemany(
                "INSERT INTO backup VALUES(?,?,?)",
                [(2, 100, 17), (9, 101, 999_999_999)],
            )
            conn.commit()
        return db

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
    def test_full_import_and_rerun_with_stub_prime_cli(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "prime"
            source.mkdir()
            db = self.make_db(source)
            prime_cli = root / "PrimeBackup.py"
            prime_cli.write_text(
                "import pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "backup_id = args[args.index('extract') + 1]\n"
                "output = pathlib.Path(args[args.index('-o') + 1])\n"
                "output.mkdir(parents=True)\n"
                "(output / 'level.dat').write_bytes(b'same contents')\n",
                encoding="utf-8",
            )
            repo = root / "vault"
            exe = Path(os.environ["ANVIL_VAULT_EXE"]).resolve()
            subprocess.run([exe, "init", repo], check=True, capture_output=True, text=True)
            original = db.read_bytes()
            command = [
                sys.executable,
                str(Path(__file__).with_name("import_prime_backup.py")),
                "--vault",
                str(exe),
                "--repo",
                str(repo),
                "--source",
                str(source),
                "--prime-backup",
                str(prime_cli),
            ]
            subprocess.run(command, check=True, capture_output=True, text=True)
            subprocess.run(command, check=True, capture_output=True, text=True)

            with closing(sqlite3.connect(repo / "vault.db")) as vault:
                snapshots = vault.execute(
                    "SELECT id,created FROM snapshots ORDER BY id"
                ).fetchall()
                mapping = vault.execute(
                    "SELECT source_id,snapshot FROM prime_imports ORDER BY source_id"
                ).fetchall()
            self.assertEqual(snapshots, [(1, 100), (2, 101)])
            self.assertEqual(mapping, [(2, 1), (9, 2)])
            self.assertEqual(db.read_bytes(), original)


if __name__ == "__main__":
    unittest.main()
