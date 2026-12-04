"""一个 MCDR 进程协调一个世界。耗时的 IPC 和等待均在工作线程。"""
import json
import os
import re
import threading
import time
import uuid
from pathlib import Path

from mcdreforged.api.all import RAction, RColor, RText, RTextList

from .peer import Peer, TransportError, byte_size, note_text, positive, short_note
from .setup import backend_path


DEFAULTS = {
    'allow_imported_rollback': False, 'prefix': '!!vault', 'repository': 'anvil-vault-repo',
    'instance': '', 'executable': '', 'world': '', 'extra_worlds': [],
    'verify_on_backup': False,
    'save_off_regex': ['(?:System chat: )?Automatic saving is now disabled', '(?:System chat: )?Saving is already turned off'],
    'saved_regex': ['Saved the game', 'Saved the world', 'System chat: Saved the game'],
    'save_on_regex': ['(?:System chat: )?Automatic saving is now enabled', '(?:System chat: )?Saving is already turned on'],
    'save_timeout_seconds': 600, 'post_save_delay_ms': 0, 'stop_timeout_seconds': 180,
    'confirm_seconds': 60, 'countdown_seconds': 10, 'interval_minutes': 0,
}


def sync_directory(path):
    if os.name == 'posix':
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


class Journal:
    def __init__(self, folder):
        self.path = Path(folder) / 'pending.json'

    def save(self, record, phase):
        # 初次用 x 排除覆盖旧请求；后续相同请求原子替换。残缺记录也会阻止新任务。
        first = 'phase' not in record
        record['phase'] = phase
        dest = self.path if first else self.path.with_suffix('.tmp')
        with dest.open('x' if first else 'w', encoding='utf8') as f:
            json.dump(record, f, ensure_ascii=False)
            f.flush()
            os.fsync(f.fileno())
        if not first:
            os.replace(dest, self.path)
        sync_directory(self.path.parent)

    def clear(self):
        self.path.unlink()
        sync_directory(self.path.parent)


class Runtime:
    def __init__(self, server, config):
        self.server = server
        self.cfg = config
        folder = Path(server.get_data_folder()).resolve()
        self.peer = Peer(dict(config, repository=str((folder / (config['repository'] or 'anvil-vault-repo')).resolve()),
                              executable=str(backend_path(folder, config['executable'], config['instance']))))
        self.journal = Journal(folder)
        self.patterns = {}
        for name in ('save_off', 'saved', 'save_on'):
            values = config[name + '_regex']
            if not isinstance(values, list) or not values:
                raise ValueError('请配置保存回执正则 ' + name)
            # MCDR 会保留磁盘上的旧默认列表；仅补齐原默认值，服主定制的匹配规则按原样使用。
            defaults = DEFAULTS[name + '_regex']
            if name in ('save_off', 'save_on') and values == defaults[:1]:
                values = defaults
            self.patterns[name] = [re.compile(s) for s in values]
        for name in ('confirm_seconds', 'stop_timeout_seconds', 'save_timeout_seconds', 'countdown_seconds', 'interval_minutes'):
            minimum = 0 if name in ('countdown_seconds', 'interval_minutes') else 1
            if type(config[name]) is not int or not minimum <= config[name] <= 525600:
                raise ValueError('无效配置 ' + name)
        delay = config['post_save_delay_ms']
        if type(delay) is not int or not 0 <= delay <= 2**31 - 1:
            raise ValueError('无效配置 post_save_delay_ms')
        for name in ('allow_imported_rollback', 'verify_on_backup'):
            if type(config[name]) is not bool:
                raise ValueError('无效的布尔配置：' + name)
        self.cv = threading.Condition()
        self.closed = threading.Event()
        self.generation = 0
        self.last_exit = None
        self.listening = None
        self.matched = False
        self.prompt = None
        self.writer = None
        self.read_slot = threading.BoundedSemaphore(4)
        self.interval_start = time.monotonic()
        # 热加载没有历史加入事件；不能把空集合当成空服。
        self.players_known = not server.is_server_running()
        self.players = set()
        self.activity = 0
        self.saved_activity = None

    def close(self):
        with self.cv:
            self.closed.set()
            self.cv.notify_all()

    def shutdown(self):
        self.close()
        if not self.peer.instance:
            return
        request = 'mcdr-stop-' + uuid.uuid4().hex
        try:
            # 退出回调同步等入队回执，排空队列由后端自行完成。
            state, result = self.peer.message(request, 'stop', 'world-admin-submit',
                                              self.peer.instance, request, 'stop')
            if state != 'queued' or result:
                raise ValueError(f'意外的 stop 回执 {state!r} {result!r}')
        except (TransportError, ValueError, KeyError) as exc:
            self.server.logger.warning(f'未能确认后端接收 stop（{request}）：{exc}')
        else:
            self.server.logger.info(f'后端已接收 stop（{request}），将排空队列后退出')

    def check_open(self):
        if self.closed.is_set():
            raise RuntimeError('插件正在卸载')

    def lifecycle(self, code):
        with self.cv:
            self.generation += 1
            self.last_exit = code
            self.players_known = True
            self.players.clear()
            self.activity += 1  # 新进程即使无人加入，也应保留一版。
            self.cv.notify_all()

    def player(self, name, joined):
        with self.cv:
            self.activity += 1
            if joined:
                self.players.add(name)
            else:
                self.players.discard(name)

    def want_scheduled_backup(self):
        with self.cv:
            return not self.players_known or bool(self.players) or self.activity != self.saved_activity

    def info(self, info):
        if not info.is_from_server or info.is_user or not isinstance(info.content, str):
            return
        with self.cv:
            if not self.players_known and re.fullmatch(r'(?:System chat: )?There are 0 of a max of [0-9]+ players online:\s*', info.content):
                self.players_known = True
            if self.listening and any(r.fullmatch(info.content) for r in self.patterns[self.listening]):
                self.matched = True
                self.cv.notify_all()

    def launch(self, source, name, fn, *, read=False, quiet=False):
        with self.cv:
            if self.closed.is_set():
                return
            if read:
                busy = not self.read_slot.acquire(blocking=False)
            else:
                busy = self.writer is not None or self.journal.path.exists()
            if busy:
                if not quiet:
                    source.reply('已有任务或待处置回执，请用 status 查看')
                return
            if not read:
                self.writer = name

            def work():
                error = None
                result = None
                try:
                    result = fn()
                except Exception as exc:
                    held = '；请查看 status 和 pending.json，人工核实后接管' if self.journal.path.exists() else ''
                    error = f'{name} 未完成：{exc}{held}'
                finally:
                    with self.cv:
                        if read:
                            self.read_slot.release()
                        else:
                            self.prompt = self.writer = None
                if error:
                    self.server.logger.warning(error)
                    source.reply(error)
                elif result:
                    notify, message = result
                    notify(message)
            threading.Thread(target=work, name='AnvilVault-' + name, daemon=True).start()

    def status(self, source):
        with self.cv:
            name = self.writer or '空闲'
            if self.listening:
                command = {'save_off': 'save-off', 'saved': 'save-all flush', 'save_on': 'save-on'}[self.listening]
                name += f'（等待 {command} 回执）'
        source.reply(f'前端：{name}')
        if self.journal.path.exists():
            data = json.loads(self.journal.path.read_text(encoding='utf8'))
            source.reply(f"持久请求：{data['id']} {data['op'].split()[0]} {data['phase']}")
        source.reply('后端未释放世界请求：' + self.peer.active())

    def preflight(self, *, rollback=False):
        self.check_open()
        if self.server.get_plugin_instance('prime_backup') is not None:
            raise RuntimeError('请先卸载 Prime Backup，再由 Anvil Vault 接管世界')
        active = self.peer.active(rollback=rollback)
        if active != '-':
            raise RuntimeError('后端尚有未释放的世界请求 ' + active)

    def decision(self, source, action):
        with self.cv:
            p = self.prompt
            if not p or p['owner'] != source or not source.has_permission(2):
                source.reply('没有属于你的待确认操作')
                return
            if p['state'] not in (('open',) if action == 'confirm' else ('open', 'confirmed')):
                source.reply('已过确认或取消窗口')
                return
            p['state'] = 'confirmed' if action == 'confirm' else 'aborted'
            self.cv.notify_all()

    def confirm(self, source, action, item):
        prefix = self.cfg['prefix']
        with self.cv:
            p = self.prompt = {'owner': source, 'state': 'open'}
            if item.kind == 'imported':
                source.reply('PB 导入快照仅保留时间与备注，请人工核对原临时、保护标签及恢复目录范围')
            target = item.component(prefix)
            message = RTextList(RText(f'{action} 目标 ', RColor.gold), target,
                                RText(f'。{self.cfg["confirm_seconds"]} 秒内确认或取消：', RColor.yellow))
            if source.is_player:
                confirm = RText('[确认]', RColor.dark_green).h('点击填入确认命令；按回车确认')
                confirm.c(RAction.suggest_command, prefix + ' confirm')
                abort = RText('[取消]', RColor.red).h('点击填入取消命令；按回车取消')
                abort.c(RAction.suggest_command, prefix + ' abort')
                message.append(' ', confirm, ' ', abort)
            else:
                message.append(f'输入 {prefix} confirm 或 {prefix} abort')
            source.reply(message)
            if not self.cv.wait_for(lambda: self.closed.is_set() or p['state'] != 'open', self.cfg['confirm_seconds']):
                raise RuntimeError('确认超时')
            self.check_open()
            if p['state'] != 'confirmed':
                raise RuntimeError('已取消')
            if action == '回滚' and self.server.is_server_running():
                seconds = self.cfg['countdown_seconds']
                self.server.broadcast(f'将在 {seconds} 秒后停服回滚到 #{item.id}，发起者可用 {prefix} abort 取消')
                self.cv.wait_for(lambda: self.closed.is_set() or p['state'] == 'aborted', seconds)
            self.check_open()
            if p['state'] == 'aborted' or not source.has_permission(2):
                raise RuntimeError('已取消或权限发生变化')
            self.prompt = None

    def assert_game(self, generation, pid):
        self.check_open()
        if (self.generation != generation or self.server.is_server_running() != (pid is not None)
                or self.server.get_server_pid() != pid):
            raise RuntimeError('游戏进程状态已变化')

    def acknowledged(self, generation, pid, cmd, ack):
        with self.cv:
            self.assert_game(generation, pid)
            self.listening, self.matched = ack, False
            try:
                # 先挂接等待，再写 stdin，快速服可以立即返回回执。
                self.server.execute(cmd)
                ok = self.cv.wait_for(lambda: self.matched or self.closed.is_set() or self.generation != generation,
                                      self.cfg['save_timeout_seconds'])
                self.assert_game(generation, pid)
                if not ok or not self.matched:
                    raise RuntimeError(cmd + ' 未收到服务端确认')
            finally:
                self.listening = None

    def stop_cleanly(self, generation, pid):
        with self.cv:
            self.assert_game(generation, pid)
            if not self.server.stop():
                raise RuntimeError('软停服请求未成功')
            self.cv.wait_for(lambda: self.closed.is_set() or self.generation != generation,
                             self.cfg['stop_timeout_seconds'])
            self.assert_game(generation + 1, None)
            if self.last_exit != 0:
                raise RuntimeError('游戏进程未正常退出，退出码 ' + str(self.last_exit))

    def record(self, op, running):
        return {'id': str(uuid.uuid4()), 'instance': self.peer.instance, 'repository': self.peer.repo,
                'op': op, 'was_running': running}

    def call(self, rec, guard, verb, *args):
        # 含糊的提交/释放回执只能用原 ID 和原参数重发。格式错误直接进入人工处置。
        for attempt in range(3):
            guard()
            try:
                return self.peer.message(rec['id'], rec['op'], 'world-' + verb,
                                         rec['instance'], rec['id'], *args)
            except TransportError:
                if attempt == 2:
                    raise
                self.closed.wait(1)

    def result(self, rec, phase, guard, on_wait=None):
        self.journal.save(rec, 'submit')
        admin = phase is None
        prefix = 'admin-' if admin else ''
        args = [] if admin else [phase]
        state, value = self.call(rec, guard, prefix + 'submit', *args, *rec['op'].split())
        started = time.monotonic()
        next_notice = started + 30
        while state in ('queued', 'running', 'waiting'):
            if on_wait and time.monotonic() >= next_notice:
                on_wait(state, value, time.monotonic() - started)
                next_notice = time.monotonic() + 30
            state, value = self.call(rec, guard, prefix + 'wait', '1000')
        guard()
        if state != 'done':
            if admin and state in ('failed', 'cancelled', 'skipped'):
                self.journal.clear()
            raise RuntimeError(f'{state} {value}')
        return value

    def world(self, source, note='', *, target=None, automatic=False):
        self.preflight(rollback=target is not None)
        if target is not None:
            item = self.peer.latest() if target == 0 else self.peer.snapshot(target)
            if item.kind == 'imported' and not self.cfg['allow_imported_rollback']:
                raise RuntimeError(f'#{item.id} 是 PB 导入记录：请先独立导出，核对存档根目录和保留规则，再启用 allow_imported_rollback')
            self.confirm(source, '回滚', item)
            target = item.id
            op = f'rollback {target}'
            # 确认和倒计时期间后端可能重启；写日志、停服前重新问一次。
            self.preflight(rollback=True)
        else:
            raw = note.encode()
            if len(raw) > 4096:
                raise ValueError('备注超过 4096 UTF-8 字节')
            op = 'backup-strict' if self.cfg['verify_on_backup'] else 'backup'
            if automatic or raw:
                op += ' ' + ('automatic' if automatic else 'manual') + ' ' + (raw.hex() or '-')
        with self.cv:
            generation = self.generation
            activity = self.activity
            pid = self.server.get_server_pid()
            self.assert_game(generation, pid)
            if pid is None and (automatic or self.last_exit != 0):
                raise RuntimeError('当前无在线服务器，且未观测到可用于该操作的正常停服事件')
            if pid is not None and not self.server.is_server_startup():
                raise RuntimeError('请等待游戏启动完成')
        started = time.monotonic()
        if automatic and not self.players_known:
            self.server.execute('list')
        rec = self.record(op, pid is not None)
        self.journal.save(rec, 'prepare')
        if target is None and pid is not None:
            self.acknowledged(generation, pid, 'save-off', 'save_off')
            self.acknowledged(generation, pid, 'save-all flush', 'saved')
            delay_ms = self.cfg['post_save_delay_ms']
            if delay_ms:
                # 等待期间释放条件锁，让停服、重启和插件卸载能立即唤醒工作线程。
                with self.cv:
                    self.cv.wait_for(lambda: self.closed.is_set() or self.generation != generation,
                                     timeout=delay_ms / 1000)
                    self.assert_game(generation, pid)
        elif target is not None and pid is not None:
            self.stop_cleanly(generation, pid)
            generation += 1
        expected_pid = None if target is not None else pid
        def guard():
            self.assert_game(generation, expected_pid)
        submitted = time.monotonic()
        value = self.result(rec, 'saved' if target is None else 'stopped', guard)
        done = time.monotonic()
        if target is None:
            sid = positive(value)
            summary = f'备份完成 #{sid}'
        else:
            match = re.fullmatch(r'target=([0-9]+) protection=([0-9]+)', value)
            if not match or positive(match[1]) != target or positive(match[2]) <= target:
                raise ValueError('回滚目标或保护快照回执无效')
            summary = f'已回滚到 #{target}，回滚前的世界保存在 #{match[2]}'
        self.journal.save(rec, 'callback')
        guard()
        if pid is not None:
            if target is None:
                self.acknowledged(generation, pid, 'save-on', 'save_on')
            elif not self.server.start():
                raise RuntimeError('回滚已完成，游戏启动失败')
        self.journal.save(rec, 'release')
        state, _ = self.call(rec, self.check_open, 'release')
        if state != 'released':
            raise ValueError('缺少释放回执')
        self.journal.clear()
        if target is None:
            with self.cv:
                self.saved_activity = activity
                self.interval_start = time.monotonic()
            elapsed = time.monotonic() - started
            kind = '自动' if automatic else '手动'
            prefix = self.cfg['prefix']
            title = RText(summary, RColor.green).h('点击填入详情命令').c(RAction.suggest_command, f'{prefix} show {sid}')
            timing = f'总耗时 {elapsed:.2f}s'
            if pid is not None:
                timing += f'，保存准备 {submitted - started:.2f}s'
            timing += f'，提交至完成 {done - submitted:.2f}s'
            note_display = note_text(note)
            summary = RTextList(title, f'  {kind} · ', RText(short_note(note_display)).h(note_display),
                                '  |  ', RText(timing, RColor.aqua))
            warnings = []
            try:
                report = self.peer.backup_report(rec['id'], sid)
                if report is not None:
                    files, logical, growth = report
                    summary.append(f'  |  {files:,} 个文件，共 {byte_size(logical)}，',
                                   RText(f'分卷新增 {byte_size(growth)}', RColor.green))
                else:
                    summary.append('  |  本次体积统计不可用')
            except (TransportError, ValueError, KeyError) as exc:
                warnings.append(f'备份统计查询失败：{exc}')
                summary.append('  |  本次体积统计不可用')
            warning = self.backend_warning(rec)
            if warning:
                warnings.append(warning)
            if warnings:
                detail = f'备份 #{sid} 提示：' + '；'.join(warnings)
                self.server.logger.warning(f"{rec['id']}: {detail}")
                if not automatic and source.is_player:
                    try:
                        source.reply(RText(detail, RColor.yellow))
                    except Exception as exc:
                        self.server.logger.warning(f'无法通知备份 #{sid} 的发起玩家：{exc}')
            return self.server.broadcast, summary
        # 回滚会断开所有玩家。此时新 JVM 可能仍在启动，回执只写 MCDR 控制台。
        return self.server.logger.info, self.with_warning(rec, summary)

    def backend_warning(self, rec):
        # 许可和 release 已处理完。告警查询失败不能扣住 save-on，也不能重放回调。
        try:
            return self.peer.warning(rec['id'])
        except (TransportError, ValueError, KeyError) as exc:
            return f'未能查询维护告警：{exc}'

    def with_warning(self, rec, summary):
        warning = self.backend_warning(rec)
        if warning:
            self.server.logger.warning(f"{rec['id']}: {warning}")
            summary += f'；备份服务提示：{warning}'
        return summary

    def maintenance(self, source, target=None):
        self.preflight()
        op = 'verify-detail'
        if target is not None:
            self.confirm(source, '删除', self.peer.snapshot(target))
            self.preflight()
            op = f'delete {target}'
        rec = self.record(op, self.server.is_server_running())
        if target is None:
            source.reply('开始校验仓库，将检查 SQLite 完整性和外键、对象解码和内容校验值、快照与引用计数。')
        started = time.monotonic()
        def notify_wait(state, value, elapsed):
            stages = {'sqlite': '检查 SQLite 完整性和外键', 'plan': '准备对象读取顺序',
                      'snapshots': '核对快照根目录和元数据', 'refs': '核对对象引用计数'}
            phase = '等待后端开始校验'
            if state == 'running':
                phase = stages.get(value, '正在核对仓库')
                counts = re.fullmatch(r'objects=([0-9]+)/([0-9]+)', value)
                if counts:
                    phase = f'对象校验已完成 {int(counts[1]):,} / {int(counts[2]):,}'
            source.reply(f'{phase}，提交后已过 {elapsed:.0f}s')
        try:
            result = self.result(rec, None, self.check_open, notify_wait if target is None else None)
        except RuntimeError as exc:
            if target is None:
                raise RuntimeError(f'仓库校验未通过或未完成（{time.monotonic() - started:.2f}s），{exc}') from exc
            raise
        if target is None:
            match = re.fullmatch(r'snapshots=([0-9]+) objects=([0-9]+) packs=([0-9]+) pack_bytes=([0-9]+)', result)
            if not match:
                raise ValueError('仓库校验回执无效：' + result)
            snapshots, objects, packs, stored = map(int, match.groups())
            summary = (f'仓库校验通过，耗时 {time.monotonic() - started:.2f}s\n'
                       f'已核对 {snapshots:,} 份快照、{objects:,} 个对象。仓库有 {packs:,} 个分卷，已提交 {byte_size(stored)}。')
        else:
            if result != '1':
                raise ValueError('删除回执无效：' + result)
            summary = f'{op} 完成 {result}'
        self.journal.clear()
        return source.reply, self.with_warning(rec, summary)

    def schedule_tick(self, seconds):
        with self.cv:
            now = time.monotonic()
            if now < self.interval_start + seconds:
                return
            # 即使 launch 因写任务或 pending.json 拒绝，本轮也已消费，不排队补跑。
            self.interval_start = now
            if self.server.is_server_startup() and self.want_scheduled_backup():
                source = self.server.get_plugin_command_source()
                self.launch(source, '定时备份', lambda: self.world(source, automatic=True), quiet=True)

    def schedule(self):
        seconds = self.cfg['interval_minutes'] * 60
        if not seconds:
            return
        def loop():
            while not self.closed.wait(max(1, self.interval_start + seconds - time.monotonic())):
                self.schedule_tick(seconds)
        threading.Thread(target=loop, daemon=True, name='AnvilVault-timer').start()
