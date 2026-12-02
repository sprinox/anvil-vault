"""MCDR 插件入口。命令树负责权限，事件线程只负责唤醒等待者。"""
import re

from mcdreforged.api.all import GreedyText, Integer, Literal, RAction, RText, Text

from .peer import TransportError, positive
from .runtime import DEFAULTS, Runtime

runtime = None


def commands(rt):
    prefix = rt.cfg['prefix']
    if not re.fullmatch(r'!![A-Za-z0-9_-]+', prefix):
        raise ValueError('命令前缀需为 !! 加字母、数字、下划线或短横线')

    def help_text(src):
        src.reply(f'{prefix} make [备注] | list [页码] [--all] | show <ID> | back [ID] | '
                  'delete <ID> | confirm | abort | database validate | status')

    root = Literal(prefix).runs(help_text)
    root.then(Literal('help').runs(help_text))

    def sub(name, level):
        child = Literal(name).requires(lambda src: src.has_permission(level), lambda: '权限不足')
        root.then(child)
        return child

    def make(src, ctx):
        rt.launch(src, '备份', lambda: rt.world(src, ctx.get('note', '')))

    def sid(ctx):
        return positive(ctx['id'].removeprefix('#'))

    def show(src, ctx):
        rt.launch(src, '快照详情', lambda: src.reply(rt.peer.snapshot(sid(ctx)).component(
            prefix, interactive=src.is_player, can_manage=src.has_permission(2))), read=True)

    def back(src, ctx):
        rt.launch(src, '回滚', lambda: rt.world(src, target=sid(ctx) if 'id' in ctx else 0))

    def listing(show_all):
        def run(src, ctx):
            def work():
                page = ctx.get('page', 1)
                items, total = rt.peer.page(page, show_all)
                pages = (total + 9) // 10
                src.reply(f'共 {total} 份备份' + (f'，第 {page}/{pages} 页' if pages else ''))
                for item in items:
                    src.reply(item.component(prefix, interactive=src.is_player, can_manage=src.has_permission(2)))
                if page < pages:
                    cmd = f'{prefix} list {page + 1}' + (' --all' if show_all else '')
                    src.reply(RText('下一页  ' + cmd).c(RAction.suggest_command, cmd)
                              .h('点击填入下一页命令，按回车发送'))
            rt.launch(src, '备份列表', work, read=True)
        return run

    sub('make', 1).runs(make).then(GreedyText('note').runs(make))
    sub('show', 1).then(Text('id').runs(show))
    listing_node = sub('list', 1).runs(listing(False))
    listing_node.then(Literal('--all').runs(listing(True)))
    listing_node.then(Integer('page').in_range(1, 2**31 - 1).runs(listing(False)).then(Literal('--all').runs(listing(True))))
    sub('back', 2).runs(back).then(Text('id').runs(back))
    sub('delete', 2).then(Text('id').runs(lambda src, ctx: rt.launch(src, '删除', lambda: rt.maintenance(src, sid(ctx)))))
    sub('confirm', 2).runs(lambda src: rt.decision(src, 'confirm'))
    sub('abort', 2).runs(lambda src: rt.decision(src, 'abort'))
    sub('status', 1).runs(lambda src: rt.launch(src, '状态', lambda: rt.status(src), read=True))
    sub('database', 4).then(Literal('validate').runs(lambda src: rt.launch(src, '校验', lambda: rt.maintenance(src))))
    return root


def on_load(server, prev_module):
    global runtime
    cfg = server.load_config_simple('config.json', DEFAULTS.copy(), failure_policy='raise')
    rt = Runtime(server, cfg)
    server.register_command(commands(rt))
    server.register_help_message(cfg['prefix'], 'Anvil Vault 世界备份和回滚')
    runtime = rt
    if rt.journal.path.exists():
        server.logger.warning('发现 pending.json，写操作已暂停，请核对游戏状态和原请求回执')
    if cfg['repository'] and cfg['instance']:
        try:
            state, _ = rt.peer.message('-', 'info', 'ensure-running', rt.peer.instance)
            if state != 'info':
                raise ValueError('后端启动回执无效')
        except (TransportError, ValueError, KeyError) as exc:
            server.logger.warning(f'后端启动或连接失败，请检查服务日志并重载插件：{exc}')
    rt.schedule()


def on_info(server, info):
    if runtime is not None:
        runtime.info(info)


def on_server_start(server):
    if runtime is not None:
        runtime.lifecycle(None)


def on_server_stop(server, server_return_code):
    if runtime is not None:
        runtime.lifecycle(server_return_code)


def on_player_joined(server, player, info):
    if runtime is not None:
        runtime.player(player, True)


def on_player_left(server, player):
    if runtime is not None:
        runtime.player(player, False)


def on_mcdr_stop(server):
    if runtime is not None:
        runtime.shutdown()


def on_unload(server):
    if runtime is not None:
        runtime.close()
