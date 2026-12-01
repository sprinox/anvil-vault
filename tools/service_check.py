"""Black-box service checks on a disposable local world, including a real Java peer."""
import argparse
import mmap
import os
import shutil
from pathlib import Path
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
from contextlib import closing

ROOT = Path(__file__).resolve().parents[1]


def check(exe, tmp, region):
    repo, world = tmp / 'anvil-vault-repo', tmp / 'world'
    world.mkdir()
    (world / 'level.dat').write_bytes(b'first')
    (world / 'session.lock').write_bytes(b'not a save')
    blob = world / 'region.bin'
    blob.write_bytes(b'A' * (256 * 1024))
    if region:
        (world / 'region').mkdir()
        shutil.copyfile(region, world / 'region' / 'r.0.0.mca')

    def run(cmd, *args, ok=True):
        p = sp.run([exe, cmd, *args], cwd=tmp, capture_output=True, text=True, encoding='utf-8', timeout=15)
        assert (p.returncode == 0) == ok, (p.args, p.stderr, p.stdout)
        return p.stdout.rstrip('\r\n')

    def ctl(*args, **kwargs):
        return run('ctl', *args, **kwargs).split('\t')

    def submit(id_, *op):
        return ctl('submit', id_, *op)

    def done(id_):
        fields = ctl('wait', id_, '10000')
        assert fields[2] == 'done', fields
        return fields[3]

    def root(snap):
        with closing(sqlite3.connect(repo / 'vault.db')) as db:
            return db.execute('select root from snapshots where id=?', (snap,)).fetchone()[0]

    def serve():
        p = sp.Popen([exe, 'serve', world], cwd=tmp, stdout=sp.PIPE, text=True)
        assert p.stdout.readline().startswith('AV1\t-\tready\t'), p.poll()
        return p

    run('init')
    daemon = serve()
    jvm = None
    try:
        assert ctl('health')[2] == 'online'
        run('start', world, ok=False)
        inst = ctl('world-info')[1]
        assert ctl('world-info', inst, 'rollback')[2:] == ['-', 'rollback-check', 'info', '-']
        ctl('world-info', '0' * 32, 'rollback', ok=False)
        ctl('submit', 'unprepared', 'backup', ok=False)
        ctl('submit', 'unprepared', 'rollback', '1', ok=False)
        ctl('world-submit', inst, 'wrong-phase', 'stopped', 'backup', ok=False)
        ctl('world-submit', '0' * 32, 'wrong-instance', 'saved', 'backup', ok=False)
        sp.run(['javac', '-encoding', 'UTF-8', '--release', '17', '-d', tmp, ROOT/'examples/java/VaultPeer.java', ROOT/'tests/java/PeerHarness.java', ROOT/'tests/java/ReceiptCheck.java'], check=True, timeout=30)
        sp.run(['java', '-cp', tmp, 'ReceiptCheck'], check=True, timeout=30)
        jvm = sp.Popen(['java', '-cp', tmp, 'PeerHarness', exe, repo, world, inst], stdin=sp.PIPE, stdout=sp.PIPE, text=True)

        def java(cmd, expect):
            jvm.stdin.write(cmd + '\n'); jvm.stdin.flush()
            got = jvm.stdout.readline().rstrip('\r\n')
            assert got == expect, (cmd, expect, got, jvm.poll())

        java('dirty saved', 'writing:saved')
        assert (world / 'level.dat').read_bytes() == b'first'

        def backup(tag, op='backup', value='saved'):
            java(f'backup {tag} {op}', 'paused:' + value)
            n = done(tag)
            assert ctl('world-submit', inst, tag, 'saved', op)[4:] == ['done', n]
            java('dirty forbidden', 'paused:' + value)
            java('poll 5000', f'done {n} 0')
            return n

        n1 = backup('first', 'backup-strict')
        assert (world / 'level.dat').read_text() == 'saved'
        assert ctl('world-submit', inst, 'first', 'saved', 'backup-strict')[4] == 'released'
        ctl('world-submit', inst, 'first', 'saved', 'backup-full', ok=False)
        check_root = root(n1)
        n2 = backup('unchanged')
        assert root(n2) == check_root
        submit('w1', 'watch')
        warm = dict(kv.split('=') for kv in done('w1').split())
        if os.name == 'nt': assert int(warm['last_reused_bytes']) >= blob.stat().st_size, warm
        print('unchanged:', warm, flush=True)
        if region and os.name == 'nt': assert int(warm['last_reused_bytes']) >= region.stat().st_size + blob.stat().st_size

        if os.name == 'posix':
            config = repo / 'vault.conf'
            original = config.read_bytes()

            def counters(tag):
                submit(tag, 'watch')
                return dict(kv.split('=') for kv in done(tag).split())

            assert warm['tracking'] == 'full-read' and int(warm['last_reused_bytes']) == 0, warm
            for mode, expected in [('mtime', 'unix-mtime'), ('watch', 'unix-watch+mtime')]:
                config.write_bytes(original + f'\nunix_tracking={mode}\n'.encode())
                base = backup(mode + '-baseline')
                assert int(counters(mode + '-cold')['last_reused_bytes']) == 0
                again = backup(mode + '-unchanged')
                stats = counters(mode + '-warm')
                assert stats['tracking'] == expected, stats
                assert stats['notifications'] == ('true' if mode == 'watch' else 'false'), stats
                assert int(stats['last_reused_bytes']) >= blob.stat().st_size and root(again) == root(base), stats
                before = blob.stat()
                replacement = world / 'replacement'
                replacement.write_bytes(bytes([mode == 'watch']) * before.st_size)
                os.utime(replacement, ns=(before.st_atime_ns, before.st_mtime_ns))
                replacement.replace(blob)
                changed = backup(mode + '-replaced')
                checked = backup(mode + '-checked', 'backup-strict')
                assert root(changed) != root(base) and root(changed) == root(checked)
                assert int(counters(mode + '-strict-counter')['last_reused_bytes']) == 0
            config.write_bytes(original)

        def compare(tag):
            fast = backup(tag)
            full = backup(tag + '-full', 'backup-full')
            assert root(fast) == root(full), tag
            submit(tag + '-out', 'restore', fast)
            out = Path(done(tag + '-out'))
            assert (out / blob.name).read_bytes() == blob.read_bytes(), tag
            assert not (out / 'session.lock').exists()
            return root(fast)

        stamp = blob.stat().st_mtime_ns
        with blob.open('r+b') as f:
            f.write(b'B')
        os.utime(blob, ns=(stamp, stamp))
        assert compare('same-time') != check_root
        replacement = world / 'new.bin'
        replacement.write_bytes(b'C' * blob.stat().st_size)
        os.utime(replacement, ns=(stamp, stamp)); replacement.replace(blob)
        compare('rename')
        with blob.open('r+b') as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_WRITE) as mapping:
            mapping[0]=72; mapping.flush()
        os.utime(blob, ns=(stamp,stamp)); compare('mapped-then-closed')
        with blob.open('r+b') as f:
            f.write(b'D'); f.flush(); compare('open-writer')
            f.seek(0); f.write(b'E'); f.flush(); compare('still-open')
            mapping = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_WRITE)
        with mapping:
            mapping[0] = 70; mapping.flush(); compare('mapped')
            mapping[0] = 71; mapping.flush(); compare('still-mapped')
        (world/'empty').mkdir(); (world/'extra').write_bytes(b'extra'); compare('create')
        (world/'empty').rmdir(); (world/'extra').unlink(); compare('delete-file')

        # Java remains paused when the daemon dies before it receives the receipt.
        java('backup replay backup', 'paused:saved')
        daemon.kill(); daemon.wait(timeout=5); daemon.stdout.close()
        java('offline-poll', 'disconnected')
        java('dirty forbidden', 'paused:saved')
        ctl('world-submit', inst, 'racing', 'saved', 'backup', ok=False)
        ctl('world-release', inst, 'replay', ok=False)
        daemon = serve()
        jvm.stdin.write('poll 5000\n'); jvm.stdin.flush()
        receipt = jvm.stdout.readline().strip()
        n = done('replay')
        if receipt == 'pending': java('poll 5000', f'done {n} 0')
        else: assert receipt == f'done {n} 0', receipt
        submit('post-restart-watch', 'watch')
        assert 'last_reused_bytes=0 ' in done('post-restart-watch')

        java('annotated metadata', 'paused:saved')
        annotated = done('metadata')
        note_hex = ('\u5b9a\u65f6\t%0A\r\n' + 'X' * 4000).encode().hex()
        assert ctl('world-submit', inst, 'metadata', 'saved', 'backup', 'automatic', note_hex)[5] == annotated
        ctl('world-submit', inst, 'metadata', 'saved', 'backup', 'manual', note_hex, ok=False)
        ctl('world-submit', inst, 'metadata', 'saved', 'backup', 'automatic', 'ff', ok=False)
        ctl('world-submit', inst, 'metadata', 'saved', 'backup', 'automatic', '41', ok=False)
        ctl('world-admin-wait', inst, 'metadata', '0', ok=False)
        java('poll 1000', f'done {annotated} 0')
        ctl('world-submit', inst, 'forged', 'saved', 'backup', 'rollback-protection', '-', ok=False)
        java(f'metadata-check {annotated}', 'metadata-ok')
        ctl('world-snapshot', inst, '9223372036854775807', ok=False)
        ctl('world-list', inst, '0', '257', ok=False)

        java('dirty newer', 'writing:newer')
        java(f'rollback back {n1}', 'stopped')
        target, guard = (x.split('=')[1] for x in done('back').split())
        assert target == n1 and int(guard) > int(n)
        assert (world/'level.dat').read_bytes() == b'saved'
        java('state', 'stopped')  # Launcher has not consumed the committed switch receipt.
        assert ctl('world-submit', inst, 'back', 'stopped', 'rollback', n1)[5] == f'target={target} protection={guard}'
        java('poll 1000', f'done {target} {guard}'); java('state', 'writing:saved')
        assert run('snapshot-info', guard).split('\t')[2] == 'rollback-protection'
        protect = tmp/'from-protection'; run('restore', guard, protect)
        assert (protect/'level.dat').read_bytes() == b'newer'
        assert (protect/'session.lock').read_bytes() == b'not a save'
        assert (world.parent/f'.anvil-old-{inst}-back'/'level.dat').read_bytes() == b'newer'

        # Force the strict safety backup itself to fail; no staging, switch, or restart.
        java('dirty keep-this', 'writing:keep-this')
        config = repo/'vault.conf'; original = config.read_bytes(); config.write_text('invalid=1\n')
        java(f'rollback bad {n1}', 'stopped')
        assert ctl('wait','bad','5000')[2] == 'failed'
        assert (world/'level.dat').read_bytes() == b'keep-this'
        assert not list(world.parent.glob('.anvil-*-*-bad'))
        assert run('list').splitlines()[-1].split('\t')[0] == guard
        java('state', 'stopped')
        submit('skip', 'verify', '--after', 'bad'); assert ctl('wait','skip','2000')[2] == 'skipped'
        config.write_bytes(original)
        ctl('world-release', inst, 'bad')  # explicit operator action, not a restart grant
        jvm.stdin.write('exit\n'); jvm.stdin.flush(); assert jvm.wait(timeout=10) == 0
        submit('list', 'list'); assert '%09' in done('list')
        submit('prune', 'delete-range', '2', n2); done('prune')
        submit('verify', 'verify', '--after', 'prune'); done('verify')
        submit('stop', 'stop'); done('stop'); assert daemon.wait(timeout=5) == 0
        assert ctl('health')[2] == 'offline'
        ctl('world-info', inst, 'rollback', ok=False)  # No offline authorization.
        run('start', world, '--allow-rollback', '--no-rollback', ok=False)
        assert run('start', world, '--no-rollback').startswith('AV1\t-\tready\t')
        try:
            ctl('world-info', inst, 'rollback', ok=False)
            ctl('world-submit', inst, 'no-rollback', 'stopped', 'rollback', n1, ok=False)
            ctl('status', 'no-rollback', ok=False)
            assert ctl('world-info')[5] == '-'
            # Changing the startup policy must not hide existing durable receipts.
            assert ctl('world-submit', inst, 'back', 'stopped', 'rollback', n1)[4] == 'released'
            jvm.stdin.close(); jvm.stdout.close()
            jvm = sp.Popen(['java', '-cp', tmp, 'PeerHarness', exe, repo, world, inst], stdin=sp.PIPE, stdout=sp.PIPE, text=True)
            java(f'blocked-rollback denied {n1}', 'writing:keep-this')
            ctl('status', 'denied', ok=False)
            backup('still-enabled', value='keep-this')
            jvm.stdin.write('exit\n'); jvm.stdin.flush(); assert jvm.wait(timeout=10) == 0
        finally:
            submit('stop2', 'stop'); done('stop2')
        for _ in range(50):
            if ctl('health')[2] == 'offline': break
            time.sleep(.05)
        else: raise AssertionError('detached daemon did not exit')
    finally:
        if jvm:
            if jvm.poll() is None: jvm.kill(); jvm.wait()
            jvm.stdin.close(); jvm.stdout.close()
        if daemon.poll() is None: daemon.kill(); daemon.wait()
        daemon.stdout.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=lambda x: Path(x).resolve())
    parser.add_argument('--region', type=Path, help='also test a disposable copy of this real MCA file')
    args = parser.parse_args()
    # Leave room for the repository and socket name in Darwin's sockaddr_un.
    with tempfile.TemporaryDirectory(prefix='anvil-service-', dir='/tmp' if sys.platform == 'darwin' else None) as tmp:
        check(args.exe, Path(tmp), args.region)
    print('service and independent JVM checks passed')
