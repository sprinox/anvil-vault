"""AVP2 的单请求客户端。ctl 负责 UDS 帧和 Windows AF_UNIX 兼容。"""
import heapq
import re
import subprocess
from datetime import datetime
from pathlib import Path
from typing import NamedTuple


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
        if kind not in ('automatic', 'manual', 'imported', 'legacy', 'rollback-protection'):
            raise ValueError('未知的快照类型')
        return cls(positive(sid), int(created), kind, bytes.fromhex(note).decode())

    def display(self):
        try:
            stamp = datetime.fromtimestamp(self.created).strftime('%Y-%m-%d %H:%M:%S')
        except (ValueError, OverflowError, OSError):
            stamp = str(self.created)
        # 转义换行、控制字符，防止导入的备注在控制台伪装成另一条消息。
        return f'#{self.id}  {stamp}  {self.kind}  {self.note!r}'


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

    def active(self):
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
        last = None
        for item in self.snapshots():
            if (item.kind != 'rollback-protection' and
                    (last is None or (item.created, item.id) > (last.created, last.id))):
                last = item
        if last is None:
            raise ValueError('没有可回滚的普通备份')
        return last

    def page(self, page, show_all):
        # PB 默认按时间倒序，不等于 ID 倒序。导入旧记录或系统时钟回拨都会打破 ID 与时间的对应。
        # 只保留截至目标页的候选；深页缓存 (时间, ID)，不积累所有备注。
        window = 10 * page
        best = []
        total = 0
        for item in self.snapshots():
            if show_all or item.kind != 'rollback-protection':
                total += 1
                entry = (item.created, item.id, item if page == 1 else None)
                if len(best) < window:
                    heapq.heappush(best, entry)
                elif entry > best[0]:
                    heapq.heapreplace(best, entry)
        count = min(10, total - (page - 1) * 10)
        if count <= 0:
            return [], total
        rows = [heapq.heappop(best) for _ in range(count)]
        return [cached or self.snapshot(sid) for _, sid, cached in reversed(rows)], total
