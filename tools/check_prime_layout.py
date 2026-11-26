"""Compare direct import to native backup from independent exported revision directories."""
import argparse
from contextlib import closing
import hashlib
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

from import_prime_backup import fingerprint_database


def tree_digest(root):
    digest = {}
    for path in root.rglob('*'):
        key = path.relative_to(root).as_posix()
        if path.is_dir():
            digest[key] = None
        else:
            with path.open('rb') as stream:
                digest[key] = hashlib.file_digest(stream, 'sha256').hexdigest()
    return digest


def check(exe, source, history, temp):
    def run(*args, env=None):
        return subprocess.run([exe, *args], check=True, capture_output=True, text=True, env=env).stdout

    imported, native = temp / 'imported', temp / 'native'
    run('init', imported)
    run('init', native)
    start = time.perf_counter()
    events = run('prime-import-db', imported, source, fingerprint_database(source / 'prime_backup.db'))
    print('Direct import seconds', round(time.perf_counter() - start, 3), flush=True)
    revisions = sorted(folder for folder in history.iterdir() if folder.is_dir())
    assert len(revisions) == sum(line.startswith('ANVIL_PRIME\t') for line in events.splitlines())
    for index, folder in enumerate(revisions, 1):
        run('backup', native, folder)
        # Check file paths, bytes and empty directories against the independent input.
        with tempfile.TemporaryDirectory(dir=temp) as restore_dir:
            out = Path(restore_dir) / 'restored'
            run('restore', imported, str(index), out)
            assert tree_digest(out) == tree_digest(folder), folder

    def layout(repo):
        path = repo / 'vault.db'
        with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as db:
            roots = list(db.execute('SELECT root FROM snapshots ORDER BY id'))
            frames = list(db.execute('SELECT key,seal FROM objects JOIN frames USING(id) ORDER BY key'))
            print(repo.name, 'db_bytes', path.stat().st_size, 'objects', len(frames), 'payload_bytes',
                  db.execute('SELECT sum(length(data)) FROM frames').fetchone()[0], flush=True)
            return roots, frames

    assert layout(imported) == layout(native), 'native snapshots or encoded frames differ'
    for n in (1, 4):
        start = time.perf_counter()
        print(run('verify', imported, env={**os.environ, 'ANVIL_VERIFY_WORKERS': str(n)}).strip(),
              'workers', n, 'seconds', round(time.perf_counter() - start, 3), flush=True)
    print('All revisions and encoded frames match.', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('exe', 'source', 'history'):
        parser.add_argument(name, type=lambda arg: Path(arg).resolve())
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='anvil-layout-check-') as directory:
        check(args.exe, args.source, args.history, Path(directory))
