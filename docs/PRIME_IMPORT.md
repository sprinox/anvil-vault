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

`--source` 可指向 Prime Backup 存储根目录或其 `prime_backup.db`。导入程序直接按 DB 记录定位散装 blob 和 pack 内 chunk；对发生变化的文件，按原文件偏移串联并验证各段，再按普通备份的文件块边界和 `.mca` 编码规则入库。每次提交也更新同路径上一版的差分基准。完整相同的文件在本次运行内可直接命中已验证的文件节点。小 chunk 的已验证原文缓存上限为 32 MiB 和 4096 项，大于 1 MiB 的段按流读取。缓存被淘汰或程序重启后，数据可以从 Prime 再次读取。报告的 `unique_chunks_decoded` 计入重新解码的次数。完成后执行全仓库 `verify`。中断后使用相同参数重跑；已提交版本按仓库映射跳过，未提交版本会重新处理。不要更改源数据库或存储文件，也不要在目标仓库插入其他快照再续跑。

导入期间会生成 JSON 和 CSV 报告，默认放在仓库目录旁边，文件名包含源数据库指纹；也可用 `--report-json` 指定 JSON 路径，CSV 使用相同文件名。报告逐版本记录 Prime ID、Anvil 快照 ID、读取的存储字节、解码字节、缓存命中、逻辑文件数/目录数/字节数、处理耗时及 MiB/s；汇总还记录 Prime 存储目录和目标仓库的文件数/逻辑体积、SQLite 快照/对象数、总耗时及体积比。中断时已完成版本的报告会保留，重跑同一源和仓库会沿用逐版本指标。源目录盘点仅读取目录项和元数据，不读取文件内容，但项目数特别多时会增加启动时间。

`history.logical_bytes_sum` 是所有导出历史版本的逻辑字节总和，`destination.logical_bytes` 是最终仓库目录内文件的逻辑体积；两者的差值/比例用于观察去重和压缩效果，不是严格同口径的磁盘分配空间测量。报告中的时间包含对应步骤的墙钟耗时，不代表独占 CPU 时间。

## 校验、测试内存与复测

逐版导入结束后，JSON 的 `run.phase` 依次记录 `source_fingerprint`、`verify` 和 `done`。以 `run.success` 和 `run.verification` 判断整库校验是否完成。导入器会显示校验阶段和对象进度。完整校验默认按可用并行度使用至多 4 个解码线程，同一家族的区域差分依次核验并共享已验证的祖先。SQLite 完整性检查、目录和引用计数由协调线程处理。要在同一库对比，可在 PowerShell 设置 `$env:ANVIL_VERIFY_WORKERS = '1'` 或 `'4'` 后执行 `anvil-vault.exe verify REPO`。支持 1 至 8 个线程。

Windows **测试包**使用 `tools/prime_import_test_build.py` 作为打包入口。它每 5 秒向报告旁的 `*.memory.jsonl` 追加采样，并在阶段结束时向 JSON 的 `run.test_memory_bytes` 写入峰值。记录按 `import`、`verify`、PID、进程角色区分，单位为字节，包含工作集和私有提交内存。每次运行追加到同一采样文件，可用时间和 PID 区分。正式打包入口是 `tools/import_prime_backup.py`。

测试包会在每个新提交版本的 JSON `encoding_profile` 中记录区域编码线程上限、父帧读取与解码微秒数、跳过重复解码的已校验层数，以及精确 zlib 重放、差分评分和外层压缩的微秒数。多线程计时可能重叠。`*.memory.jsonl` 的 `cpu_seconds` 是进程累计 CPU 秒。同一 PID 相邻采样的 CPU 秒差值除以经过的墙钟秒数，可得平均使用的逻辑核数。

导入器会缓存已经解码并核验的父区域，缓存原文容量上限为 64 MiB，最多保留 512 项。每次仍从仓库读取候选差分链，核对长度、层数和每帧的 seal。只有与缓存记录逐帧一致的祖先才能省去重建，之后的差分层仍逐层核验原文哈希。跨版本反复修改同一区域时收益最大。首次遇到独立区域、缓存被挤出和刚启动续跑时仍需完整解码。缓存仅驻留内存。

对旧导入做体积 A/B 时，在另一目录初始化新仓库并指定不同的报告文件。对原仓库续跑会保留已经提交的旧布局。入库的数据对象与普通备份采用同一编码规则，最终 SQLite 文件还包含导入映射、备注、索引和页分配开销。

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
- 每个快照、导入映射和下一版使用的 `.mca` 差分基准在同一 SQLite 事务里提交。Prime 数据库指纹不一致时拒绝续跑；blob/chunk 内容则按数据库中的哈希逐项校验，不对整个存储目录预先做一遍全量散列。
