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

   首次加载插件会生成 `config/anvil_vault/config.json`。填入后端程序和仓库的绝对路径，以及 `AVP2` 后面的 32 位实例号。保存后执行 `!!MCDR plugin reload anvil_vault`，再用 `!!av status` 检查连接。例如：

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

## 真服实测：Anvil Vault 与 Prime Backup

以下为 **2026-11-30** 的同机实测：Windows x64、Ryzen 5 7640HS、约 1.53 GiB 世界、原版 Minecraft 26.3、MCDR 2.16.3。该轮 Anvil Vault 使用 `8ca9c43`，Prime Backup 使用 1.14.0。在线等待时间按玩家收到成功回执计；体积对比则把同一组七个版本依次写入各自的新仓库。详细测试配置、计时口径和限制见[完整对比记录](docs/benchmarks/live-prime-comparison-20261130.md)。

| 实测项目 | Anvil Vault | Prime Backup 默认 | Prime Backup 开启分块 |
|---|---:|---:|---:|
| 空库首次在线备份 | 207.01 秒 | 6.48 秒 | 9.19 秒 |
| 原地增量在线备份 | 0.66 秒 | 1.18 秒 | 1.20 秒 |
| 探索新区后在线备份 | 1.31 秒 | 1.25 秒 | 1.36 秒 |
| 七个版本的仓库占用 | 740.18 MiB | 1,055.49 MiB | 1,056.97 MiB |
| 七版仓库文件数 | 18 | 1,035 | 682 |
| 后六个版本新增占用 | 4.10 MiB | 48.81 MiB | 11.95 MiB |
| 恢复第七版 | 72.14 秒 | 5.61 秒 | 6.10 秒 |

这组测试里，Vault 的多版本仓库占用更小，原地增量也较快；但空库首次备份和单版恢复明显更慢。这不是对所有世界的速度保证。在线首备期间自动保存会关闭，请先在自己的服务器和世界副本上演练。

12 月 1 日在同一组世界副本上另测了**停服后的完整回滚**：从第七版回到第六版，优化前 184.65 秒，优化后 51.21 秒，包含回滚前保护备份、恢复和落盘切换，不含停服和重启。上表的“恢复第七版”只测恢复到空目录，不是回滚。[回滚分段实测](docs/benchmarks/rollback-20261201.md)

## 更多用法

- [命令行、从源码构建和日常维护](docs/CLI.md)
- [备份仓库的归档与重建](docs/ARCHIVE.md)
- [Java 后台服务接入](docs/SERVICE.md)
- [存储格式与 MCA 差分原理](docs/V3_REVIEW_GUIDE.md)
- [测试方法和其他性能记录](docs/VALIDATION.md)

## 鸣谢

本项目大幅度参考了 [TISUnion/PrimeBackup](https://github.com/TISUnion/PrimeBackup)。
