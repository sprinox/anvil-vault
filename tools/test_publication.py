"""Real AVP2 jobs; faults affect only the disposable repository's mirror."""
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path


@unittest.skipUnless(os.environ.get('ANVIL_VAULT_EXE'), 'requires CLI')
class Publication(unittest.TestCase):
    def test_receipts_across_mirror_failure_and_restart(self):
        exe = Path(os.environ['ANVIL_VAULT_EXE']).resolve()
        # macOS TMPDIR can leave too little room for the Unix socket name.
        with tempfile.TemporaryDirectory(dir='/tmp' if sys.platform == 'darwin' else None) as tmp:
            repo, world = Path(tmp) / 'repo', Path(tmp) / 'world'
            world.mkdir()
            (world / 'level.dat').write_bytes(b'unchanged')

            def cli(cmd, *args):
                return subprocess.run([exe, cmd, repo, *args], capture_output=True,
                                      check=True, encoding='utf-8', timeout=20).stdout.rstrip('\r\n')

            def ctl(*args):
                return cli('ctl', *args).split('\t')

            def serve():
                p = subprocess.Popen([exe, 'serve', repo, world], stdout=subprocess.PIPE, text=True)
                self.assertIn('ready', p.stdout.readline())
                return p

            cli('init')
            cli('backup', world)
            mirror = repo / 'MIRROR.avc'
            mirror.unlink()
            mirror.mkdir()  # Neither rename nor MoveFileEx can replace a directory with a file.
            daemon = serve()
            try:
                inst = ctl('world-info')[1]
                ctl('world-submit', inst, 'save', 'saved', 'backup-strict')
                self.assertEqual(ctl('world-wait', inst, 'save', '10000')[4:], ['done', '2'])
                ctl('world-release', inst, 'save')
                ctl('world-admin-submit', inst, 'del', 'delete', '1')
                self.assertEqual(ctl('world-admin-wait', inst, 'del', '10000')[4:], ['done', '1'])
                ctl('world-admin-submit', inst, 'missing', 'delete', '99')
                self.assertEqual(ctl('world-admin-wait', inst, 'missing', '10000')[4], 'failed')
                for job in ('save', 'del'):
                    self.assertIn('mirror', ctl('world-warning', inst, job)[5])
                ctl('submit', 'halt', 'stop')
                self.assertEqual(daemon.wait(10), 0)
                daemon.stdout.close()
                # Mimic a pre-fix queue and an interruption between publication and job completion.
                with closing(sqlite3.connect(repo / 'service-v2.db')) as db:
                    db.execute("UPDATE jobs SET state='failed', result='old error' WHERE req='save'")
                    db.execute("UPDATE jobs SET state='running', result='' WHERE req='del'")
                    db.commit()
                daemon = serve()
                self.assertEqual(ctl('status', 'save')[2:], ['done', '2'])
                self.assertEqual(ctl('world-admin-wait', inst, 'del', '0')[4:], ['done', '1'])
                self.assertEqual(ctl('status', 'missing')[2], 'failed')
                mirror.rmdir()
                cli('repair-mirror')
                self.assertEqual(mirror.read_bytes(), (repo / 'CURRENT.avc').read_bytes())
                cli('compact')
                cli('verify')
                cli('restore', '2', Path(tmp) / 'out')
                self.assertEqual((Path(tmp) / 'out/level.dat').read_bytes(), b'unchanged')
            finally:
                if daemon.poll() is None:
                    daemon.kill()
                daemon.wait(10)
                daemon.stdout.close()


if __name__ == '__main__':
    unittest.main()
