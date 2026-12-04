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

   首次加载插件会生成 `config/anvil_vault/config.json`。填入后端程序和仓库的绝对路径，以及 `AVP2` 后面的 32 位实例号。保存后执行 `!!MCDR plugin reload anvil_vault`，再用 `!!vault status` 检查连接。此后 MCDR 启动时会自动启动离线的后端，正常退出时也会通知后端排空队列并停止。例如：

   ```json
   {
     "executable": "D:/tools/anvil-vault-windows-x64.exe",
     "repository": "D:/mc-backups",
     "instance": "替换成 world-info 输出的实例号",
     "prefix": "!!vault"
   }
   ```
4. 游戏内用 `!!vault make 更新模组前` 创建带备注的备份，完成提示会列出耗时、文件数、还原后的大小和本次分卷新增量。用 `!!vault list` 翻页浏览历史，用 `!!vault database validate` 检查整个仓库。点击列表中的编号可填入详情命令，点击 `[>]` 或 `[x]` 可填入回滚或删除命令；按回车后才会发送。只有具备管理权限的玩家才会看到回滚和删除按钮；这两项操作仍需确认。

更完整的安装、权限、保存时序和故障处理见 [MCDR 安装指南](docs/MCDR.md)。迁移 Prime Backup 历史时，Windows 用户从同一发布下载 `anvil-prime-import-windows-x64.zip`，Linux 和 macOS 用户下载 `import_prime_backup.py` 搭配对应平台的主程序。用法见[整库导入指南](docs/PRIME_IMPORT.md)。

## 实测表现

### 创建 263 版备份（2026-12-03）

在 Windows 上逐版回放同一个 Minecraft 世界，只写回变化的数据，末版世界为 1.53 GiB。本轮只测 Anvil Vault（`4c6debc`），263 版均使用 NTFS USN 跟踪，末版已恢复并逐文件校验。Prime Backup 1.14.0 的数字沿用同一批快照的上轮实测，当时开启了分块和文件属性复用。创建时间从提交到收到完成回执，不含世界回放、游戏保存和恢复校验。

| 项目 | Anvil Vault（本轮） | Prime Backup（上轮） |
|---|---:|---:|
| 保存 263 版后的磁盘占用 | 2.44 GiB | 9.38 GiB |
| 仓库文件数 | 49 | 6,287 |
| 创建 263 版的总耗时 | 36 分 56 秒 | 75 分 32 秒 |
| 后续 262 版的单次创建耗时（中位数） | 4.83 秒 | 10.04 秒 |
| 回放写入超过 100 MiB 的 29 版合计耗时 | 16 分 57 秒 | 18 分 50 秒 |

这组历史里，AV **少占 74.0% 的磁盘空间，创建总耗时少 51.1%**，逐版对照有 233 次快于 PB。与上一轮 AV 相比，大改动的 29 版省了 2 分 54 秒，后续备份的中位数从 3.83 秒升到 4.83 秒。[逐版分析](docs/benchmarks/incremental-burst-20261203.md#263-版完整回放) · [测试方法](tools/pb_replay/av-only.md)

![AV 与 PB 保存 263 版后的累计磁盘占用](docs/benchmarks/repository-size-263.png)

![263 个快照的创建耗时对比：蓝色圆点为 AV，橙色空心菱形为 PB。三幅散点图的横轴依次为单版仓库净增占用、世界回放写入量和仓库总占用](docs/benchmarks/size-time-263.png)

### 随机还原 20 版到空目录

两款工具分别把相同的 20 个随机快照还原到空目录，20 版的目录结构和文件内容均核对一致。下表只计还原耗时。Anvil Vault 于 2026-12-03 重测，Prime Backup 沿用 2026-12-02 的结果（建库时开启分块、关闭文件属性复用）。

| 项目 | Anvil Vault | Prime Backup |
|---|---:|---:|
| 完整还原 20 版的总耗时 | 9 分 06 秒 | 8 分 47 秒 |
| 单次还原耗时（中位数） | 28.91 秒 | 21.66 秒 |
| 单次还原耗时（P95） | 33.08 秒 | 42.55 秒 |
| 还原更快的快照数 | 6 版 | 14 版 |

**空目录还原不能完全代表真实服务器的回滚耗时。** 停服并完成保护备份后，AV 可以复用与目标快照内容一致的 MCA 文件。默认回滚会校验这些文件，再复制到暂存目录，跳过从仓库重建的步骤。开启就地回滚时，会直接保留这些文件，跳过重写。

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
