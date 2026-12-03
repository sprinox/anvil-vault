# 从 Prime Backup 导入完整历史（Windows x64）

将 ZIP 全部解压到同一目录。包内含 `anvil-prime-import.exe` 和配套的 `anvil-vault.exe`，可直接在没有安装 Python 的电脑上使用。

1. 停止 Prime Backup/MCDR，让数据库正常关闭。准备完整的 `pb_files` 源目录，包括 `prime_backup.db` 及其引用的 `blobs/`、`packs/`。支持 Prime Backup 数据库格式 v4。
2. 在解压目录打开 PowerShell。将下面两条命令的路径换成自己的。第一次导入使用新建的空仓库，源和目标放在互不包含的目录中。导入期间保持源库离线并让导入器独占目标仓库。

```powershell
.\anvil-vault.exe init 'D:\vault'
.\anvil-prime-import.exe --source 'D:\prime_backup\pb_files' --repo 'D:\vault'
```

3. 导入器逐版提交快照，最后校验整库。JSON 和 CSV 报告默认在目标仓库旁，记录各版耗时、文件数和体积。JSON 中的 `run.success` 为 `true` 表示本次导入和校验成功。

如果中断，保留仓库旁的 `vault.prime-import-state` 断点文件，保持源、目标及已有快照不变，重新执行第二条命令即可续跑。`--memory-mib 4096` 可将内存预算设为 4096 MiB。`SHA256SUMS.txt` 列出包内程序和本说明的 SHA-256。
