# Anvil Vault

Anvil Vault 给 Minecraft Java 世界做增量备份。它会复用没有变化的内容，也支持整库校验、恢复和从 Prime Backup 直接导入备份历史。

## MCDR 接入：简明教程

1. 准备 MCDReforged 2.12.2 或更新版本（Python 3.9+），再从[最新发布](https://github.com/sprinox/anvil-vault/releases)下载与你的系统对应的 `anvil-vault` 程序，以及同一发布里的 `AnvilVault-*.mcdr` 插件包。把程序放到固定位置；Windows 下面的命令以 `anvil-vault-windows-x64.exe` 为例。
2. 选择一个**不在世界目录内**的仓库目录。首次使用时初始化一次，然后用 `start` 启动后台服务；就绪后即可关闭终端。把 `D:/minecraft/server/world` 换成实际世界目录，已有仓库不需要重复 `init`。

   ```powershell
   .\anvil-vault-windows-x64.exe init D:/mc-backups
   .\anvil-vault-windows-x64.exe start D:/mc-backups D:/minecraft/server/world
   ```

   Linux/macOS 先给下载的程序加执行权限（`chmod +x 文件名`），再替换示例中的程序名和路径。需要禁用回滚时，启动服务加 `--no-rollback`；默认允许回滚。
3. 把 `.mcdr` 放进 MCDR 的 `plugins/` 目录并重载插件（或重启 MCDR）。服务运行时，在另一个终端执行下面命令，记下输出中的世界实例号：

   ```powershell
   .\anvil-vault-windows-x64.exe ctl D:/mc-backups world-info
   ```

   首次加载插件会生成 `config/anvil_vault/config.json`。填入后端程序和仓库的绝对路径，以及 `AVP2` 后面的 32 位实例号。保存后执行 `!!MCDR plugin reload anvil_vault`，再用 `!!av status` 检查连接。此后 MCDR 启动时会自动启动离线的后端，正常退出时也会通知后端排空队列并停止。例如：

   ```json
   {
     "executable": "D:/tools/anvil-vault-windows-x64.exe",
     "repository": "D:/mc-backups",
     "instance": "替换成 world-info 输出的实例号",
     "prefix": "!!av"
   }
   ```
4. 游戏内用 `!!av make 更新模组前` 创建带备注的备份，用 `!!av list` 浏览历史。点击列表中的编号可填入详情命令，点击 `[>]` 或 `[x]` 可填入回滚或删除命令；按回车后才会发送。只有具备管理权限的玩家才会看到回滚和删除按钮；这两项操作仍需确认。

更完整的安装、权限、保存时序和故障处理见 [MCDR 安装指南](docs/MCDR.md)。已有 Prime Backup 数据请看[整库导入指南](docs/PRIME_IMPORT.md)。

## 实测表现

### 创建 263 版备份（2026-12-03）

在 Windows 上逐版回放同一个 Minecraft 世界的历史，只把变动写回世界目录，再让两个程序分别备份。末版世界为 1.53 GiB。Prime Backup 1.14.0 同时开启分块和文件属性复用；Anvil Vault（`1c15e94`）在全部 263 版中都使用 NTFS USN 跟踪变更。下表只计创建备份的时间，不含世界回放和校验。

| 项目 | Anvil Vault | Prime Backup |
|---|---:|---:|
| 保存 263 版后的磁盘占用 | 2.44 GiB | 9.38 GiB |
| 仓库文件数 | 48 | 6,287 |
| 创建 263 版的总耗时 | 39 分 15 秒 | 75 分 32 秒 |
| 后续 262 版的单次创建耗时（中位数） | 3.83 秒 | 10.04 秒 |

这组历史里，Anvil Vault **少占 74.0% 的磁盘空间，创建总耗时少 48.0%**，263 次中有 230 次更快。单看回放写入超过 100 MiB 的 29 版，AV 合计用了 19 分 51 秒，PB 用了 18 分 50 秒。两边均恢复并校验了末版。[测试方法与复现步骤](tools/pb_replay/使用说明.md)

### 随机还原 20 版（独立测试）

这项测试使用此前创建的仓库（Prime Backup 开启分块、关闭文件属性复用），本轮没有重测。分别把相同的 20 个快照还原到空目录，逐版核对目录结构和文件内容，结果一致。下表不含校验时间；Prime Backup 有 16 版还原更快。

| 项目 | Anvil Vault | Prime Backup |
|---|---:|---:|
| 完整还原 20 版的总耗时 | 11 分 25 秒 | 8 分 47 秒 |
| 单次完整还原耗时（中位数） | 36.14 秒 | 21.66 秒 |

### 真服在线备份与停服回滚

2026-11-30，在 Ryzen 5 7640HS、Windows x64 的服务器上运行原版 Minecraft 26.3 和 MCDR 2.16.3，世界约 1.53 GiB。下表记录玩家发出备份命令到收到成功回执的时间。[七版真服测试记录](docs/benchmarks/live-prime-comparison-20261130.md)

| 玩家等待时间 | Anvil Vault（`8ca9c43`） | Prime Backup 1.14.0 默认 | Prime Backup 1.14.0 开启分块 |
|---|---:|---:|---:|
| 空库首次备份 | 207.01 秒 | 6.48 秒 | 9.19 秒 |
| 原地增量备份 | 0.66 秒 | 1.18 秒 | 1.20 秒 |
| 探索新区后备份 | 1.31 秒 | 1.25 秒 | 1.36 秒 |

在线首备期间服务器会关闭自动保存，建议先用自己的世界副本演练。12 月 2 日在同一组世界副本上测试停服回滚，从第七版回到第六版，复用内容相同的 MCA 后，耗时从 **52.06 秒降到 26.94 秒**，复测为 **27.21 秒**。计时从开始创建回滚前的保护备份，到恢复的世界切换就位为止。[回滚分段实测](docs/benchmarks/rollback-20261201.md)

## 更多用法

- [命令行、从源码构建和日常维护](docs/CLI.md)
- [备份仓库的归档与重建](docs/ARCHIVE.md)
- [Java 后台服务接入](docs/SERVICE.md)
- [存储格式与 MCA 差分原理](docs/V3_REVIEW_GUIDE.md)
- [测试方法和其他性能记录](docs/VALIDATION.md)

## 鸣谢

本项目大幅度参考了 [TISUnion/PrimeBackup](https://github.com/TISUnion/PrimeBackup)。
