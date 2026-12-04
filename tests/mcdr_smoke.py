"""Run with MCDR's Python. Exercises a packed plugin, real MCDR and a real vault daemon.

The disposable game subprocess speaks vanilla stdin/stdout. No Minecraft jar is needed.
"""
import json
import os
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import nullcontext
from pathlib import Path

from ruamel.yaml import YAML


GAME = '''import json, sys
from pathlib import Path

def log(msg): print('[12:34:56] [Server thread/INFO]: ' + msg, flush=True)
log('Starting minecraft server version 1.20.4')
log('Done (0.200s)! For help, type "help"')
for line in sys.stdin:
    cmd = line.strip().removeprefix('execute at @p run ')
    if cmd == 'save-off': log('Saving is already turned off')
    elif cmd == 'save-all flush':
        log('<Alex> Saved the game')
        log('await-flush')
    elif cmd == 'ack-flush': log('Saved the game')
    elif cmd == 'save-on': log('Automatic saving is now enabled')
    elif cmd == 'stop': break
    elif cmd.startswith('tellraw '): log('tellraw ' + str(json.loads(cmd.split(' ', 2)[2])))
    elif cmd.startswith('player '): log('<Alex> ' + cmd[7:])
'''


def run(root, exe, package, *, allow_rollback):
    def cli(*args):
        return subprocess.check_output([exe, *args], cwd=root, encoding='utf8', timeout=15).strip()
    def ctl(*args):
        return cli('ctl', repo, *args)
    repo = root / 'r'
    game = root / 'server'
    world = game / 'world'
    world.mkdir(parents=True)
    data = world / 'example.dat'
    data.write_bytes(b'original')
    (game / 'game.py').write_text(GAME, encoding='utf8')
    subprocess.run([sys.executable, '-m', 'mcdreforged', 'init'], cwd=root, check=True, stdout=subprocess.DEVNULL)
    yaml = YAML()
    config_path = root / 'config.yml'
    conf = yaml.load(config_path)
    conf.update({'advanced_console': False, 'check_update': False, 'disable_console_color': True,
                 'start_command': [sys.executable, '-u', 'game.py']})
    with config_path.open('w', encoding='utf8') as f:
        yaml.dump(conf, f)
    shutil.copy(package, root / 'plugins')
    plugin = root / 'config' / 'anvil_vault'
    plugin.mkdir(parents=True)
    if allow_rollback:
        # 从空目录出发，让打包后的插件创建仓库、绑定实例并完成后续回滚。
        (game / 'world_nether').mkdir()
        repo = plugin / 'anvil-vault-repo'
        shutil.copy2(exe, plugin / ('anvil-vault.exe' if os.name == 'nt' else 'anvil-vault'))
        service = nullcontext(None)
    else:
        cli('init', repo)
        service = subprocess.Popen([exe, 'serve', repo, world, '--no-rollback'], stdout=subprocess.PIPE)
    with service as daemon:
        try:
            settings = {'countdown_seconds': 1, 'save_timeout_seconds': 10}
            if allow_rollback:
                settings['extra_worlds'] = ['world_nether']
            if daemon is not None:
                assert b'ready' in daemon.stdout.readline()
                inst = ctl('world-info').split('\t')[1]
                request = ctl('stop').split('\t')[1]
                assert daemon.wait(timeout=10) == 0
                assert ctl('status', request).endswith('\tdone\tdrained')
                assert '\toffline' in ctl('stop')
                mismatch = subprocess.run([exe, 'ctl', repo, 'ensure-running', '0' * 32], capture_output=True)
                assert mismatch.returncode and '\toffline\t' in ctl('health')
                settings.update(executable=str(exe), repository='../../r', instance=inst)
            (plugin / 'config.json').write_text(json.dumps(settings), encoding='utf8')
            proc = subprocess.Popen([sys.executable, '-u', '-m', 'mcdreforged', 'start'], cwd=root,
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    text=True, encoding='utf8', errors='replace', bufsize=1,
                                    env=dict(os.environ, PYTHONUTF8='1', PYTHONIOENCODING='utf-8'))
            logs = queue.Queue()
            thread = threading.Thread(target=lambda: [logs.put(s.rstrip()) for s in proc.stdout], daemon=True)
            thread.start()
            def send(s):
                proc.stdin.write(s + '\n')
                proc.stdin.flush()
            def expect(text):
                end = time.monotonic() + 18
                seen = []
                while time.monotonic() < end:
                    try:
                        line = logs.get(timeout=.3)
                    except queue.Empty:
                        if proc.poll() is not None:
                            break
                        continue
                    seen.append(line)
                    if text in line:
                        return line
                raise AssertionError(f'missing {text!r} in ' + '\n'.join(seen))
            def terminal():
                assert ctl('world-info').endswith('\t-')
                assert not (plugin / 'pending.json').exists()
            def exit_mcdr():
                ctl('submit', 'verify-before-exit', 'verify')
                send('stop')
                assert proc.wait(timeout=20) == 0
                if daemon is not None:
                    assert daemon.wait(timeout=10) == 0
                until = time.monotonic() + 10
                while '\toffline\t' not in ctl('health'):
                    assert time.monotonic() < until, 'daemon did not exit'
                    time.sleep(.05)
                assert '\tdone\t' in ctl('status', 'verify-before-exit')

            try:
                expect('Done (0.200s)')
                inst = json.loads((plugin / 'config.json').read_text(encoding='utf8'))['instance']
                assert len(inst) == 32 and inst == ctl('world-info').split('\t')[1]
                if not allow_rollback:
                    send('!!vault back')  # Even with no snapshots this must reject the policy first.
                    expect('--no-rollback')
                    terminal()
                send('!!vault make example 中文')
                expect('await-flush')
                assert ctl('world-list', inst, '0', '10').endswith('\tdone\t-')
                send('!!vault make duplicate')
                expect('已有任务')
                send('ack-flush')
                done = expect('备份完成 #1')
                if '分卷新增' not in done:
                    expect('分卷新增')
                terminal()
                if not allow_rollback:
                    send('!!vault back 1')
                    expect('--no-rollback')
                    terminal()
                    exit_mcdr()
                    return
                send('!!vault list')
                expect('共 1 份备份')
                assert '8 B' in expect('example 中文')
                send('!!vault list 99')
                expect('超出范围')
                send('!!vault show #1')
                assert '1 个文件' in expect('example 中文')
                send('player !!vault delete 1')
                expect('权限不足')
                send('!!vault delete 1')
                expect('删除 目标 [#1]')
                send('!!vault abort')
                expect('已取消')
                extra = game / 'world_nether' / 'example.dat'
                extra.write_bytes(b'after snapshot')
                data.write_bytes(b'before rollback')
                send('!!vault back')
                expect('回滚 目标 [#1]')
                send('!!vault confirm')
                expect('已回滚到 #1，回滚前的世界保存在 #2')
                terminal()
                assert data.read_bytes() == b'original' and extra.parent.is_dir() and not extra.exists()
                assert 'rollback-protection' in ctl('world-snapshot', inst, '2')
                send('!!vault list --all')
                expect('共 2 份备份')
                assert '回滚保护' in expect('[#2]')
                send('!!vault back')
                expect('回滚 目标 [#1]')
                send('!!vault abort')
                expect('已取消')
                send('!!vault database validate')
                expect('仓库校验通过')
                expect('已核对 2 份快照')
                send('!!vault delete 2')
                expect('删除 目标 [#2]')
                send('!!vault confirm')
                expect('delete 2 完成')
                terminal()
                exit_mcdr()
            finally:
                if proc.poll() is None:
                    try:
                        send('!!MCDR server stop')
                        send('!!MCDR exit')
                        proc.wait(timeout=5)
                    except (OSError, subprocess.TimeoutExpired):
                        proc.kill()
                        proc.wait()
                thread.join(3)
                proc.stdin.close()
                proc.stdout.close()
        finally:
            try:
                ctl('stop')
            finally:
                if daemon is not None:
                    try:
                        daemon.wait(timeout=5)
                    except (OSError, subprocess.SubprocessError):
                        daemon.kill()
                        daemon.wait()


if __name__ == '__main__':
    for allowed in (False, True):
        with tempfile.TemporaryDirectory(prefix='avm') as directory:
            run(Path(directory), Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), allow_rollback=allowed)
    print('MCDR packed-plugin smoke passed')
