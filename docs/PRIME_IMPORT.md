# 从 Prime Backup 导入完整历史

`tools/import_prime_backup.py` 直接读取 Prime Backup v4 SQLite 数据库及其 `blobs/`、`packs/` 数据，不调用 Prime Backup CLI，也不逐版解压到临时目录。它按 Prime 备份 ID 递增，将每版 base/delta fileset 合并成 Anvil 快照。重复内容仍会成为独立快照；Prime ID 有空洞时不会漏掉后续记录。源 ID、创建时间（秒）和新快照 ID 保存在仓库 `vault.db` 的 `prime_imports` 表中。

## 前提

- 目标是已经 `init`、且没有任何快照的 Anvil Vault 仓库。导入期间停止 Anvil Vault daemon 和其他写入程序。发生并发写入时，导入器会在下一个版本拒绝继续。
- Prime Backup 使用 v4 数据库 schema。SQLite 以只读模式打开；数据库、blob 和 pack 均不会被修改。直接导入程序校验 Prime 数据库哈希方法对应的每个 blob/chunk 内容哈希及逻辑大小，再在 Anvil 仓库事务内发布快照。
- 导入前停止 Prime Backup/MCDR，并正常关闭其数据库。若 `prime_backup.db-wal` 或 `prime_backup.db-journal` 存在，工具会拒绝开始；不要在源端运行迁移、清理、整理或备份作业。
- 使用 Python 脚本时需要 Python 3 和已构建的 Anvil Vault 程序；Windows 测试包提供独立导入器 exe，不需要目标机安装 Python。两种方式都不需要 Prime Backup 程序或其依赖。损坏/缺失的 blob 或 pack、不可表示的路径及不支持的文件类型会使当前版本失败，不会发布不完整快照。

## 执行

先在新目录初始化目标仓库，再运行：

```powershell
python tools/import_prime_backup.py `
  --vault .\target\release\anvil-vault.exe `
  --repo D:\vault `
  --source D:\prime_backup\pb_files `
  --report-json D:\reports\import.json
```

`--source` 可指向 Prime Backup 存储根目录或其 `prime_backup.db`。导入程序直接按 DB 记录定位散装 blob 和 pack 内 chunk；相同 blob/chunk 跨版本复用 Anvil 内的已验证缓存，避免重复读取 Prime 存储。完成后执行全仓库 `verify`。中断后使用相同参数重跑；已提交版本按仓库映射跳过，未提交版本会重新处理。不要更改源数据库或存储文件，也不要在目标仓库插入其他快照再续跑。

导入期间会生成 JSON 和 CSV 报告，默认放在仓库目录旁边，文件名包含源数据库指纹；也可用 `--report-json` 指定 JSON 路径，CSV 使用相同文件名。报告逐版本记录 Prime ID、Anvil 快照 ID、读取的存储字节、解码字节、缓存命中、逻辑文件数/目录数/字节数、处理耗时及 MiB/s；汇总还记录 Prime 存储目录和目标仓库的文件数/逻辑体积、SQLite 快照/对象数、总耗时及体积比。中断时已完成版本的报告会保留，重跑同一源和仓库会沿用逐版本指标。源目录盘点仅读取目录项和元数据，不读取文件内容，但项目数特别多时会增加启动时间。

`history.logical_bytes_sum` 是所有导出历史版本的逻辑字节总和，`destination.logical_bytes` 是最终仓库目录内文件的逻辑体积；两者的差值/比例用于观察去重和压缩效果，不是严格同口径的磁盘分配空间测量。报告中的时间包含对应步骤的墙钟耗时，不代表独占 CPU 时间。

## 测试包

Windows 测试 ZIP 包含 `anvil-vault.exe` 和 `anvil-prime-import.exe`。把两个 exe 放在同一目录，先初始化空目标仓库，再运行：

```powershell
.\anvil-vault.exe init D:\vault
.\anvil-prime-import.exe `
  --repo D:\vault `
  --source D:\prime_backup\pb_files `
  --report-json D:\reports\import.json
```

导入器 exe 会自动使用同目录的 `anvil-vault.exe`。测试包不包含源备份或 Prime Backup 程序，也不要求目标机安装 Python。

导入映射可用以下查询查看：

```sql
SELECT source_id, source_created, snapshot
FROM prime_imports
ORDER BY source_id;
```

删除某个导入快照时映射会保留为空快照号的墓碑；导入器会拒绝在原任务上重建已删除的版本，避免悄悄改变序列。需要重建时初始化新的空仓库。

## 保留边界

- Prime Backup 的 `timestamp` 秒部分会保留；纳秒部分会截断，因为当前 Anvil Vault 快照格式的 `created` 字段以 Unix 秒为单位。快照顺序按 Prime Backup ID，而不是时间排序；两者不一致时 `list` 仍按 Anvil Vault ID 展示。
- 文件内容在导入时按 Prime 数据库记录的 hash method 校验 blob/chunk 哈希及大小，并由 Anvil 严格存储后才提交。符号链接、特殊文件、目标平台无法表示的名称及 ACL、所有者、权限位等不属于 Anvil 当前恢复格式，不能保证迁移保留。
- 每个快照、导入映射和缓存索引在同一 SQLite 事务里提交。Prime 数据库指纹不一致时拒绝续跑；blob/chunk 内容则按数据库中的哈希逐项校验，不对整个存储目录预先做一遍全量散列。
