# Anvil Vault

Anvil Vault 给 Minecraft Java 版的世界存档做增量备份，也能备份普通文件夹。没改过的数据不用重复存。比如更新模组前留一份备份，出了问题就能把更新前的世界恢复出来。

**用 MCDR 开服？** 先看[插件安装指南](docs/MCDR.md)。装好后，在游戏里输入 `!!av make 修村庄之前` 就能留一份带备注的备份，`!!av list` 可以查看历史。已有 Prime Backup 存档的，可以[一次导入整个备份历史](docs/PRIME_IMPORT.md)，不用逐个解压。

## 在命令行试一次

先关掉游戏或停服。下面以 Windows PowerShell 为例：在 `anvil-vault.exe` 所在目录运行，把路径换成自己的。`D:\mc-history` 是用来存备份的新目录，不要放进 `world` 里，也不要把 `world` 放进它里面。

```powershell
.\anvil-vault.exe init D:\mc-history
.\anvil-vault.exe backup D:\mc-history D:\server\world --note "修村庄之前"
.\anvil-vault.exe list D:\mc-history
.\anvil-vault.exe restore D:\mc-history 1 D:\world-restored
```

不写仓库路径也可以：在同一个工作目录依次运行 `anvil-vault init`、`anvil-vault backup D:\server\world`、`anvil-vault list`，备份会存到该目录下的 `anvil-vault-repo`。

`init` 只做一次，以后再备份只要运行 `backup`。恢复时把 `1` 换成想要的备份号。`world-restored` 要用一个还不存在的目录名，这样恢复出来的是副本，不会覆盖原来的世界。

## 更多用法

- [从源码构建、命令行选项和日常维护](docs/CLI.md)
- [把备份库复制到另一块硬盘，或重建损坏的索引](docs/ARCHIVE.md)
- [从 Java 接入后台服务](docs/SERVICE.md)
- [存储格式与 MCA 差分原理](docs/V3_REVIEW_GUIDE.md) · [测试和性能记录](docs/VALIDATION.md)
