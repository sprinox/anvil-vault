"""Linux/glibc black-box allocator benchmark on a disposable, flat, loose PB v4 fixture.

No allocator is installed or configured globally. See docs/benchmarks/allocators-linux.md.
"""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import sqlite3
from statistics import median
import subprocess as sp
import sys
import tempfile
import time

from import_prime_backup import fingerprint_database


def require(ok, message):
    if not ok:
        raise RuntimeError(str(message))


def sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def fixture(source):
    db = source / 'prime_backup.db'
    versions = []
    with closing(sqlite3.connect(db.as_uri() + '?mode=ro', uri=True)) as con:
        require(con.execute('SELECT version,hash_method FROM db_meta').fetchall() == [(4, 'sha256')], 'fixture format')
        for base, delta, count in con.execute('SELECT fileset_id_base,fileset_id_delta,file_count FROM backup ORDER BY id'):
            require(not con.execute('SELECT 1 FROM file WHERE fileset_id=? LIMIT 1', (delta,)).fetchone(), 'fixture must have full base filesets')
            files = {}
            for name, key, mode, role, codec, storage in con.execute('SELECT path,hex(blob_hash),mode,role,blob_compress,blob_storage_method FROM file WHERE fileset_id=?', (base,)):
                require(name not in ('', '.', '..') and Path(name).name == name and mode >> 12 == 8 and role == 1 and codec == 'plain' and storage == 1, 'fixture must contain only flat, loose plain files')
                h = key.lower()
                require(re.fullmatch('[0-9a-f]{64}', h), 'invalid digest')
                files[name] = source / 'blobs' / h[:2] / h
            require(len(files) == count and count, 'unexpected manifest size')
            versions.append(files)
    require(len(versions) >= 2, 'need multiple snapshots')
    for p in set().union(*(v.values() for v in versions)):
        require(sha(p) == p.name, 'invalid source blob')
    return versions


def checkout(world, files, previous):
    # Replace names only in our private world, never write through a source hardlink.
    for old in previous.keys() - files.keys():
        (world / old).unlink()
    for name, blob in files.items():
        if previous.get(name) != blob:
            (world / name).unlink(missing_ok=True)
            os.link(blob, world / name)


def environment(lib):
    env = {k: v for k, v in os.environ.items() if not k.startswith(('MALLOC', 'MIMALLOC_', 'TCMALLOC_', 'GLIBC_TUNABLES', 'LD_', 'ANVIL_'))}
    if lib:
        env['LD_PRELOAD'] = str(lib)
    return env


def probe(exe, env, expected):
    p = sp.run([exe], env={**env, 'LD_DEBUG': 'bindings'}, capture_output=True)
    pattern = re.compile(rf"binding file {re.escape(str(exe))} \[0\] to (\S+) \[0\]: normal symbol [`'](malloc|calloc|free|realloc|posix_memalign)'")
    found = {sym: Path(lib).resolve().name for lib, sym in pattern.findall(p.stderr.decode(errors='replace'))}
    require(set(found) == {'malloc', 'calloc', 'free', 'realloc', 'posix_memalign'} and all(v == expected for v in found.values()), found)
    return found


def cli(exe, *args):
    p = sp.run([exe, *args], env=environment(None), text=True, capture_output=True, timeout=180)
    require(not p.returncode, (args, p.stderr))
    return p.stdout.strip().split('\t')


def usage(p):
    _, code, u = os.wait4(p.pid, 0)
    p.returncode = os.waitstatus_to_exitcode(code)
    require(not p.returncode, (p.args[1:2], p.returncode))
    return {'peak_kib': u.ru_maxrss, 'cpu_s': round(u.ru_utime + u.ru_stime, 4)}


def memory(pid):
    lines = (Path('/proc') / str(pid) / 'smaps_rollup').read_text().splitlines()
    return {k: int(v.split()[0]) for line in lines if ':' in line for k, v in [line.split(':', 1)] if k in ('Rss', 'Pss', 'Private_Dirty', 'Anonymous')}


def valid(env, args, file):
    # Unmeasured correctness check; use the same allocator for the offline verification.
    sp.run(args, env=env, stdout=sp.DEVNULL, stderr=file, check=True, timeout=300)


def imported(exe, repo, source, fingerprint, env, stderr, count):
    start = time.monotonic()
    args = [exe, 'prime-import-db', repo, source, fingerprint, '--memory-mib', '1536', '--mca-cache-mib', '128']
    with sp.Popen(args, env=env, stdout=sp.PIPE, stderr=stderr, text=True) as p:
        arrivals = []
        for line in p.stdout:
            if line.startswith('ANVIL_PRIME\t'):
                event = json.loads(line.split('\t', 1)[1])
                require(event['status'] == 'imported', event)
                arrivals.append(time.monotonic() - start)
        stats = usage(p)
    end = time.monotonic() - start
    require(len(arrivals) == count, arrivals)
    valid(env, [exe, 'verify', repo], stderr)
    return dict(**stats, wall_s=round(end, 4), tail_s=round(end-arrivals[-1], 4), events_s=[round(i, 4) for i in arrivals])


def served(exe, repo, world, versions, env, stderr, idle):
    world.mkdir()
    ctl = lambda *a: cli(exe, 'ctl', repo, *a)
    def watch(tag):
        ctl('submit', tag, 'watch')
        status = ctl('wait', tag, '30000')
        require(status[2] == 'done', status)
        return int(dict(x.split('=', 1) for x in status[3].split())['mca_cache_bytes'])

    with sp.Popen([exe, 'serve', repo, world], env=env, stdout=sp.PIPE, stderr=stderr, text=True) as p:
        try:
            require(p.stdout.readline().startswith('AV1\t-\tready\t'), 'daemon failed to start')
            inst = ctl('world-info')[1]
            row = {'startup': memory(p.pid), 'backup_s': [], 'after_backup': []}
            previous = {}
            for i, files in enumerate(versions, 1):
                checkout(world, files, previous)
                previous = files
                tag = f'b{i}'
                t = time.monotonic()
                ctl('world-submit', inst, tag, 'saved', 'backup')
                for _ in range(12):
                    fields = ctl('world-wait', inst, tag, '30000')
                    if fields[4] not in ('running', 'queued'):
                        break
                require(fields[:3] == ['AVP2', inst, tag] and fields[4:] == ['done', str(i)], fields)
                ctl('world-release', inst, tag)
                row['backup_s'].append(round(time.monotonic() - t, 4))
                row['after_backup'].append(memory(p.pid))
            row['cache_bytes'] = watch('before-verify')
            time.sleep(idle)
            row['idle'] = memory(p.pid)
            # Existing service policy drops its MCA parent cache before an independent verify.
            ctl('submit', 'v', 'verify')
            for _ in range(12):
                checked = ctl('wait', 'v', '30000')
                if checked[2] not in ('queued', 'running'):
                    break
            require(checked[2] == 'done', checked)
            row['post_verify_cache_bytes'] = watch('after-verify')
            time.sleep(idle)
            row['post_verify_idle'] = memory(p.pid)
            ctl('submit', 'stop', 'stop')
            row.update(usage(p))
        finally:
            if p.returncode is None:
                p.kill()
                p.wait()
    return row


def run_case(args, name, kind, lib, versions, ref, repeat):
    env = environment(lib)
    with tempfile.TemporaryDirectory(prefix='av-alloc-', dir=args.scratch) as tmp:
        tmp = Path(tmp)
        repo = tmp / 'r'
        cli(args.exe, 'init', repo)
        with (repo / 'vault.conf').open('a') as f:
            f.write('\nworkers=4\nmemory_mib=1536\nmca_cache_mib=128\nunix_tracking=full\n')
        with tempfile.TemporaryFile(mode='w+') as log:
            try:
                if kind == 'import':
                    row = imported(args.exe, repo, args.source, ref, env, log, len(versions))
                else:
                    row = served(args.exe, repo, tmp / 'w', versions, env, log, args.idle)
                restored = tmp / 'out'
                valid(env, [args.exe, 'restore', repo, str(len(versions)), restored], log)
            except Exception:
                log.seek(0)
                print(log.read()[-4000:], flush=True)
                raise
        require({p.name: sha(p) for p in restored.iterdir()} == {n: b.name for n,b in versions[-1].items()}, 'wrong restored tree')
        with closing(sqlite3.connect((repo/'vault.db').as_uri()+'?mode=ro', uri=True)) as conn:
            roots = [x[0] for x in conn.execute('SELECT hex(root) FROM snapshots ORDER BY id')]
            require(len(roots) == len(versions), roots)
        row.update(allocator=name, workload=kind, repeat=repeat, roots=roots,
                   pack_bytes=sum(p.stat().st_size for p in (repo/'packs').glob('*.avp')))
        return row


def print_summary(rows):
    print('allocator  import_s  import_peak_MiB  backups_s  daemon_peak_MiB  idle_MiB  post_verify_idle_MiB')
    for name in dict.fromkeys(row['allocator'] for row in rows):
        imports = [r for r in rows if r['allocator'] == name and r['workload'] == 'import']
        serves = [r for r in rows if r['allocator'] == name and r['workload'] == 'serve']
        def med(group, key):
            return median(key(r) for r in group)
        def peak(r):
            return r['peak_kib'] / 1024
        print(f"{name:8}  {med(imports, lambda r: r['wall_s']):8.2f}  {med(imports, peak):15.1f}  "
              f"{med(serves, lambda r: sum(r['backup_s'])):9.2f}  {med(serves, peak):15.1f}  "
              f"{med(serves, lambda r: r['idle']['Rss'] / 1024):8.1f}  "
              f"{med(serves, lambda r: r['post_verify_idle']['Rss'] / 1024):20.1f}")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    for arg in ('exe', 'source', 'scratch', 'output'):
        ap.add_argument(arg, type=Path)
    for lib in ('mimalloc', 'jemalloc', 'tcmalloc'):
        ap.add_argument('--'+lib, type=Path, required=True)
    ap.add_argument('--repeat', type=int, default=3)
    ap.add_argument('--idle', type=float, default=10)
    args = ap.parse_args()
    if sys.platform != 'linux':
        ap.error('requires Linux/glibc with /proc and dynamically linked malloc symbols')
    args.exe, args.source, args.scratch = [x.resolve(strict=True) for x in (args.exe, args.source, args.scratch)]
    require(not args.scratch.is_relative_to(args.source) and not args.output.resolve().is_relative_to(args.source), 'scratch/output must be outside source')
    require(args.source.stat().st_dev == args.scratch.stat().st_dev, 'hardlinks need one filesystem')
    require(not args.output.exists() and args.repeat > 0 and args.idle > 0, 'new output and positive repeat/idle required')
    libs = {n: getattr(args, n).resolve(strict=True) for n in ('mimalloc','jemalloc','tcmalloc')}
    libs = {'glibc': None, **libs}
    bindings = {n: probe(args.exe, environment(lib), lib.name if lib else 'libc.so.6') for n,lib in libs.items()}
    versions = fixture(args.source)
    ref = fingerprint_database(args.source / 'prime_backup.db')
    result = dict(binary=sha(args.exe), source=ref, platform=platform.platform(), affinity=sorted(os.sched_getaffinity(0)),
                  bindings=bindings, idle_s=args.idle, rows=[])
    ref_roots = None
    # Rotate the allocator order, inverting workload order on alternating rounds. Never run cases concurrently.
    names = list(libs)
    for r in range(args.repeat):
        order = names[r % len(names):] + names[:r % len(names)]
        for name in order:
            for kind in (('import', 'serve') if r % 2 == 0 else ('serve', 'import')):
                row = run_case(args, name, kind, libs[name], versions, ref, r+1)
                if ref_roots is None:
                    ref_roots = row['roots']
                require(ref_roots == row['roots'], 'snapshot roots differ')
                result['rows'].append(row)
                # Publish complete rows, including if a later case fails.
                with tempfile.NamedTemporaryFile(mode='w', dir=args.output.parent, delete=False) as f:
                    json.dump(result, f, indent=2)
                    f.write('\n')
                os.replace(f.name, args.output)
                print(r+1, name, kind, round(row.get('wall_s', sum(row.get('backup_s', []))), 2), row['peak_kib'], flush=True)
    print_summary(result['rows'])


if __name__ == '__main__':
    main()
