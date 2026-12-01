"""AVP2 的单请求客户端。ctl 负责 UDS 帧和 Windows AF_UNIX 兼容。"""
import re
import subprocess
from datetime import datetime
from pathlib import Path
from typing import NamedTuple

from mcdreforged.api.all import RAction, RColor, RText, RTextList


class TransportError(Exception):
    pass


def positive(text):
    if not re.fullmatch(r'[1-9][0-9]{0,18}', text) or int(text) >= 2**63:
        raise ValueError('无效的快照号 ' + repr(text))
    return int(text)


class Snapshot(NamedTuple):
    id: int
    created: int
    kind: str
    note: str

    @classmethod
    def parse(cls, row):
        sid, created, kind, note = row.split('\t')
        if kind not in ('automatic', 'manual', 'imported', 'rollback-protection'):
            raise ValueError('未知的快照类型')
        return cls(positive(sid), int(created), kind, bytes.fromhex(note).decode())

    def timestamp(self):
        try:
            return datetime.fromtimestamp(self.created).strftime('%Y-%m-%d %H:%M:%S')
        except (ValueError, OverflowError, OSError):
            return str(self.created)

    def component(self, prefix, *, interactive=False, can_manage=False):
        """创建安全的聊天组件；所有点击只填入命令，不会直接执行写操作。"""
        colors = {
            'automatic': RColor.dark_aqua,
            'manual': RColor.gold,
            'imported': RColor.light_purple,
            'rollback-protection': RColor.dark_gray,
        }
        detail = RText(f'#{self.id}', RColor.gold)
        if interactive:
            detail.h('点击填入详情命令，按回车发送').c(RAction.suggest_command, f'{prefix} show {self.id}')
        parts = [RText('[', RColor.gray), detail, RText(']', RColor.gray)]
        if interactive and can_manage:
            restore = RText(' [>]', RColor.dark_green)
            restore.h('点击填入回滚命令；按回车后仍需确认目标、权限及倒计时')
            restore.c(RAction.suggest_command, f'{prefix} back {self.id}')
            delete = RText(' [x]', RColor.red).h('点击填入删除命令；按回车后仍需确认')
            delete.c(RAction.suggest_command, f'{prefix} delete {self.id}')
            parts.extend((restore, delete))
        parts.extend((
            RText('  ' + self.timestamp(), RColor.aqua),
            RText('  ' + self.kind, colors[self.kind]),
            RText('  ' + repr(self.note), RColor.white),
        ))
        return RTextList(*parts)


class Peer:
    def __init__(self, cfg):
        self.instance = cfg['instance']
        self.repo = cfg['repository']
        self.exe = cfg['executable']

    def message(self, job, op, *args):
        if not re.fullmatch('[0-9a-f]{32}', self.instance) or not Path(self.repo).is_absolute():
            raise ValueError('请在 config.json 填写绝对仓库路径和 world-info 返回的实例号，再重载插件')
        try:
            result = subprocess.run([self.exe, 'ctl', self.repo, *args], capture_output=True,
                                    stdin=subprocess.DEVNULL, timeout=15,
                                    creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise TransportError(str(exc)) from exc
        if result.returncode:
            raise TransportError(result.stderr[:1024].decode(errors='replace').strip() or 'ctl 执行失败')
        # ctl 输出的是 Rust writeln! 的一条记录。禁止混入第二条消息。
        text = result.stdout.decode().removesuffix('\n').removesuffix('\r')
        if '\n' in text or '\r' in text:
            raise ValueError('AVP2 回执有多行')
        fields = text.split('\t')
        if len(fields) != 6 or fields[:4] != ['AVP2', self.instance, job, op]:
            raise ValueError('AVP2 回执实例、请求号或操作不匹配')
        escapes = {'25': '%', '09': '\t', '0A': '\n', '0D': '\r'}
        value = re.sub(r'%(.{0,2})', lambda m: escapes[m[1]], fields[5])
        return fields[4], value

    def active(self, *, rollback=False):
        if rollback:
            state, value = self.message('-', 'rollback-check', 'world-info', self.instance, 'rollback')
        else:
            state, value = self.message('-', 'info', 'world-info')
        if state != 'info':
            raise ValueError('world-info 回执无效')
        return value

    def warning(self, job):
        state, value = self.message(job, 'warning', 'world-warning', self.instance, job)
        if state != 'info':
            raise ValueError('维护告警回执无效')
        return value

    def snapshot(self, sid):
        state, row = self.message(str(sid), 'snapshot', 'world-snapshot', self.instance, str(sid))
        item = Snapshot.parse(row)
        if state != 'done' or item.id != sid:
            raise ValueError('快照详情与目标不一致')
        return item

    def snapshots(self):
        cursor = 0
        while True:
            state, data = self.message(str(cursor), 'list', 'world-list', self.instance, str(cursor), '256')
            marker, *rows = data.split('\n')
            items = [Snapshot.parse(row) for row in rows]
            last = cursor
            for item in items:
                if item.id <= last:
                    raise ValueError('快照顺序无效')
                last = item.id
            if (state != 'done' or len(items) > 256 or
                    marker != '-' and (len(items) != 256 or marker != str(last))):
                raise ValueError('快照分页回执无效')
            yield from items
            if marker == '-':
                return
            cursor = last

    def latest(self):
        items, _ = self.page(1, False)
        if not items:
            raise ValueError('没有可回滚的普通备份')
        return items[0]

    def page(self, page, show_all):
        if page < 1:
            raise ValueError('页码必须为正整数')
        state, data = self.message(str(page), 'page', 'world-page', self.instance, str(page),
                                   'all' if show_all else 'normal')
        header, *rows = data.split('\n')
        if state != 'done' or not re.fullmatch(r'0|[1-9][0-9]*', header):
            raise ValueError('快照分页回执无效')
        total = int(header)
        items = [Snapshot.parse(row) for row in rows]
        if (len(items) != max(0, min(10, total - (page - 1) * 10)) or
                any((a.created, a.id) <= (b.created, b.id) for a, b in zip(items, items[1:])) or
                not show_all and any(i.kind == 'rollback-protection' for i in items)):
            raise ValueError('快照分页回执无效')
        return items, total
