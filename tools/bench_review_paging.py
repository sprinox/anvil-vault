"""Compare PB import peak working set and MCDR paging on disposable Windows fixtures."""
import argparse
from contextlib import closing
import hashlib
import json
from pathlib import Path
from runpy import run_path
import sqlite3
from statistics import median
import subprocess as sp
import sys
import tempfile
from time import perf_counter

from bench_allocators_fixture import SCHEMA
from import_prime_backup import fingerprint_database

TOOLS = Path(__file__).resolve().parent
HISTORY = 1536
WIDTH = 700
PER_DIR = 32


def fixture(root, *, wide):
    root.mkdir()
    data = b'0123456789'
    digest = hashlib.sha256(data).digest()
    path = root / 'blobs' / digest.hex()[:2] / digest.hex()
    path.parent.mkdir(parents=True)
    path.write_bytes(data)
    names = ([f'd{d:05}/f{i:03}' for d in range(WIDTH) for i in range(PER_DIR)]
             if wide else ['data'])
    source = root / 'prime_backup.db'
    with closing(sqlite3.connect(source)) as db, db:
        db.executescript(SCHEMA)
        db.execute('ALTER TABLE backup ADD COLUMN comment TEXT')
        db.executemany('INSERT INTO fileset VALUES(?,?)', [(1, 0), (2, 1)])
        db.execute("INSERT INTO blob VALUES(1,1,?,'plain',10,10)", (digest,))
        if wide:
            db.executemany('INSERT INTO file(fileset_id,path,role,mode) VALUES(1,?,1,16877)',
                           ((f'd{d:05}',) for d in range(WIDTH)))
        db.executemany("INSERT INTO file VALUES(1,?,1,33188,NULL,1,1,?,'plain',10,10)",
                       ((name, digest) for name in names))
        db.executemany('INSERT INTO backup VALUES(?,?,0,1,2,?,?,?)',
                       ((i, 100 + i % 67, len(names) + (WIDTH if wide else 0), 10 * len(names),
                         f'history-{i}') for i in range(1, 2 if wide else HISTORY + 1)))
    return fingerprint_database(source)


def measure_page(peer, page):
    original = peer.message
    calls = 0

    def call(*args):
        nonlocal calls
        calls += 1
        return original(*args)

    peer.message = call
    times = []
    for _ in range(6):
        calls = 0
        t = perf_counter()
        items, total = peer.page(page, False)
        times.append(1000 * (perf_counter() - t))
        assert total == HISTORY
    return items, {'median_ms': round(median(times[1:]), 2), 'ctl_calls': calls}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('baseline_exe', type=Path, help='Windows release build of the pre-review source')
    ap.add_argument('exe', type=Path, help='Windows release build with world-page')
    ap.add_argument('baseline_peer', type=Path, help='pre-review mcdr/anvil_vault/peer.py')
    args = ap.parse_args()
    if sys.platform != 'win32' or not __debug__:
        ap.error('run on Windows without -O')
    old, new = args.baseline_exe.resolve(strict=True), args.exe.resolve(strict=True)
    peers = [run_path(str(p))['Peer'] for p in
             (args.baseline_peer, TOOLS.parent / 'mcdr' / 'anvil_vault' / 'peer.py')]
    with tempfile.TemporaryDirectory(prefix='avb') as tmp:
        root = Path(tmp)
        wide, small = root / 'wide', root / 'small'
        fingerprint = fixture(wide, wide=True)
        roots = []
        for i, exe in enumerate([old, new]):
            repo = root / f'r{i}'
            sp.run([exe, 'init', repo], check=True)
            result = json.loads(sp.check_output([sys.executable, TOOLS / 'memory_windows.py', '--',
                                                 exe, 'prime-import-db', repo, wide, fingerprint]))
            with closing(sqlite3.connect(repo / 'vault.db')) as db:
                roots.append(db.execute('SELECT hex(root) FROM snapshots').fetchone()[0])
            print(['old', 'new'][i], 'peak_working_set', result['peak_working_set'], flush=True)
        assert roots[0] == roots[1]
        print('root', roots[0], flush=True)
        world, repo = root / 'w', root / 'list'
        world.mkdir()
        sp.run([new, 'init', repo], check=True)
        sp.run([new, 'prime-import-db', repo, small, fixture(small, wide=False)],
               stdout=sp.DEVNULL, check=True)
        with sp.Popen([new, 'serve', repo, world], stdout=sp.PIPE) as daemon:
            try:
                assert b'ready' in daemon.stdout.readline()
                instance = sp.check_output([new, 'ctl', repo, 'world-info']).decode().split('\t')[1]
                cfg = dict(instance=instance, repository=str(repo), executable=str(new))
                expected = {}
                for label, peer in zip(('old', 'new'), peers):
                    for page in (1, 100):
                        items, data = measure_page(peer(cfg), page)
                        assert expected.setdefault(page, items) == items
                        print(label, 'page', page, data, flush=True)
            finally:
                if daemon.poll() is None:
                    try:
                        sp.run([new, 'ctl', repo, 'submit', 'finish', 'stop'], check=True, timeout=5)
                        daemon.wait(timeout=8)
                    finally:
                        if daemon.poll() is None:
                            daemon.terminate()


if __name__ == '__main__':
    main()
