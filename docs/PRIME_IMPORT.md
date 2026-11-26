# 从 Prime Backup 导入完整历史

`tools/import_prime_backup.py` 会按 Prime Backup 的原始备份 ID 递增，逐个导出并导入每个版本。重复内容仍会成为独立快照；Prime Backup 编号有空洞时不会漏掉后续记录。Anvil Vault 的快照 ID 是新分配的，源 ID、源创建时间（秒）和新快照 ID 保存在仓库 `vault.db` 的 `prime_imports` 表中。

## 前提

- 目标是已经 `init`、且没有任何快照的 Anvil Vault 仓库。导入期间停止 Anvil Vault daemon 和其他写入程序。发生并发写入时，导入器会在下一个版本拒绝继续。
- Prime Backup 使用 v4 数据库 schema。工具以只读方式枚举原数据库，并复制一份临时数据库供 Prime Backup CLI 使用；源数据库不会迁移或写入。Prime Backup 的 pack/blob 文件只读访问。
- 导入前停止 Prime Backup/MCDR，并正常关闭其数据库。若 `prime_backup.db-wal` 或 `prime_backup.db-journal` 存在，工具会拒绝开始；不要在源端运行迁移、清理、整理或备份作业。
- 需要 Python 3、可运行的 PrimeBackup.pyz（及其依赖）和已构建的 Anvil Vault 程序。导出必须完整成功；损坏 blob、缺失 pack、不可表示的路径或 Anvil Vault 不支持的文件类型都会使该版本失败，不会发布不完整快照。

## 执行

先在新目录初始化目标仓库，再运行：

```powershell
python tools/import_prime_backup.py `
  --vault .\target\release\anvil-vault.exe `
  --repo D:\vault `
  --source D:\prime_backup\pb_files `
  --prime-backup D:\PrimeBackup.pyz
```

`--source` 可指向 Prime Backup 存储根目录或其 `prime_backup.db`。每次只把一个历史版本解压到系统临时目录，再严格校验并提交。完成后导入器会执行一次全仓库 `verify`。中断后使用相同参数重跑；已提交的源版本根据仓库内事务映射跳过，未完成导出的版本会重新处理。不要更改源数据库，也不要在目标仓库中插入其他快照再续跑。

导入映射可用以下查询查看：

```sql
SELECT source_id, source_created, snapshot
FROM prime_imports
ORDER BY source_id;
```

删除某个导入快照时映射会保留为空快照号的墓碑；导入器会拒绝在原任务上重建已删除的版本，避免悄悄改变序列。需要重建时初始化新的空仓库。

## 保留边界

- Prime Backup 的 `timestamp` 秒部分会保留；纳秒部分会截断，因为当前 Anvil Vault 快照格式的 `created` 字段以 Unix 秒为单位。快照顺序按 Prime Backup ID，而不是时间排序；两者不一致时 `list` 仍按 Anvil Vault ID 展示。
- 文件内容由 Prime Backup 的默认严格导出验证，并在 Anvil Vault 内严格校验后才提交。符号链接、特殊文件、无法映射到目标平台的名称及 ACL、所有者、权限位等不属于 Anvil Vault 当前恢复格式，不能保证迁移保留。
- 断点状态与每个快照在同一 SQLite 事务里提交。Prime Backup 数据库指纹不一致时会拒绝续跑。指纹保护数据库文件；pack 内容由逐版导出校验，不对所有 pack 预先做一次全量散列。
