"""MCDR 的本地路径和首次仓库绑定。"""
import os
import re
import shutil
import sys
from pathlib import Path


def backend_path(folder, name, pinned):
    # 配置优先；空配置兼容发布页上的原文件名，避免首次安装必须改名。
    standard = 'anvil-vault.exe' if os.name == 'nt' else 'anvil-vault'
    if name and name != 'anvil-vault':
        return (folder / name).resolve()
    names = [standard]
    if os.name == 'nt':
        names.append('anvil-vault-windows-x64.exe')
    elif sys.platform == 'darwin':
        names.append('anvil-vault-macos-arm64')
    elif sys.platform.startswith('linux'):
        names.extend(('anvil-vault-linux-x64', 'anvil-vault-linux-x64-musl'))
    for candidate in names:
        if (folder / candidate).is_file():
            return folder / candidate
    if pinned and name == 'anvil-vault':  # 早期安装显式使用 PATH
        old = shutil.which(name)
        if old:
            return Path(old).resolve()
    return folder / standard


def world_path(server, override):
    work = Path(server.get_mcdr_config()['working_directory'])
    if not override:
        override = 'world'
        props = work / 'server.properties'
        if props.is_file():
            for line in props.read_bytes().splitlines():
                match = re.fullmatch(rb'\s*level-name(?:\s*[=:]\s*|\s+)(.*)', line)
                if match:
                    value = match[1].decode('utf8').strip()
                    if not value or '\\' in value:
                        raise ValueError('请在插件配置的 world 中填写实际世界目录')
                    override = value
    return (work / override).resolve()


def connect(rt):
    peer = rt.peer
    repo = Path(peer.repo)
    if not Path(peer.exe).is_file():
        raise ValueError(f'找不到后端程序 {peer.exe}，请把对应平台的发布文件放在插件配置目录，或设置 executable')
    if peer.instance:
        state, _ = peer.message('-', 'info', 'ensure-running', peer.instance)
        if state != 'info':
            raise ValueError('后端启动回执无效')
        return
    if rt.journal.path.exists():
        raise ValueError('发现 pending.json，请核对原仓库和实例号后重载')
    if (repo / 'service-v2.db').exists():
        raise ValueError(f'仓库 {repo} 已经绑定服务，请核对世界，将 ctl 的 world-info 输出中的实例号填入 instance 后重载')
    world = world_path(rt.server, rt.cfg['world'])
    if world == repo or world in repo.parents or repo in world.parents:
        raise ValueError(f'世界与仓库路径重叠：{world} 和 {repo}')
    if not world.is_dir():
        raise ValueError(f'找不到世界目录 {world}。游戏启动完成时会重试，自定义存档请设置 world')
    if not repo.exists():
        repo.parent.mkdir(parents=True, exist_ok=True)
        peer.run('init', repo)
    peer.run('start', repo, world)
    info = peer.run('ctl', repo, 'world-info')
    match = re.fullmatch(r'AVP2\t([0-9a-f]{32})\t-\tinfo\tinfo\t-', info)
    if not match:
        raise ValueError('首次绑定未收到空闲实例回执，请核对仓库服务状态')
    instance = match[1]
    rt.server.save_config_simple(dict(rt.cfg, instance=instance), 'config.json')
    rt.cfg['instance'] = peer.instance = instance
    rt.server.logger.info(f'已绑定世界 {world}，仓库 {repo}')
