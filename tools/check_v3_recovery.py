"""Exercise v3 measurement, range deletion and indexless recovery on an isolated repository."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from prune_fixture import copy_v3
from repo_measure import repository_sizes
from sequence import inventory


def prune_and_restore(exe, repo, last_source, work, ids):
    def run(op, *args):
        return subprocess.check_output([exe, op, repo, *map(str, args)], text=True).strip()

    assert [int(row.split()[0]) for row in run('list').splitlines()] == ids
    totals = repository_sizes(repo)
    assert totals['pack_bytes'] == sum(p.stat().st_size for p in (repo / 'packs').glob('*.avp')) > 0
    assert totals['repo_bytes'] == sum(p.stat().st_size for p in repo.rglob('*') if p.is_file())
    assert totals['repo_bytes'] > totals['pack_bytes'] and totals['repo_allocated_bytes'] > 0
    last = ids[-1]
    assert run('delete-range', ids[0], ids[-2]) == f'deleted {len(ids) - 1}'
    assert run('list').split()[0] == str(last)
    assert run('scrub').startswith('packs=')
    # Only this disposable synthetic repository loses its index, never a user argument.
    (repo / 'vault.db').unlink()
    run('rebuild-index')
    assert run('verify').startswith('verified 1 snapshots,')
    run('restore', last, work / 'restored')
    assert inventory(work / 'restored') == inventory(last_source)
    assert run('delete', last) == 'deleted 1'
    assert run('verify') == 'verified 0 snapshots, 0 objects'
    assert not list((repo / 'packs').glob('*.avp'))
    print(f'v3 prune, rebuild and SHA-256 restore passed: {totals}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=Path)
    opts = parser.parse_args()
    if not __debug__:
        parser.error('run without -O; this check uses assertions')
    exe = opts.exe.resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        repo, world = work / 'repo', work / 'world'
        (world / 'empty').mkdir(parents=True)
        (world / 'stable').write_bytes(b'shared')
        subprocess.run([exe, 'init', repo], check=True)
        ids = []
        for i in range(5):
            (world / 'broken.mca').write_bytes(bytes([i]) * 16384)
            ids.append(int(subprocess.check_output([exe, 'backup', repo, world])))
        scratch = work / 'copy'
        copy_v3(repo, scratch)
        prune_and_restore(exe, scratch, world, work, ids)
        original = subprocess.check_output([exe, 'list', repo], text=True)
        assert [int(row.split()[0]) for row in original.splitlines()] == ids


if __name__ == '__main__':
    main()
