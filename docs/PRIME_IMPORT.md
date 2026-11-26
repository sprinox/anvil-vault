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
  --report-json D:\reports\import.json `
  --memory-mib 4096
```

`--source` 可指向 Prime Backup 存储根目录或其 `prime_backup.db`。导入程序直接按 DB 记录定位散装 blob 和 pack 内 chunk；对发生变化的文件，按原文件偏移串联并验证各段，再按普通备份的文件块边界和 `.mca` 编码规则入库。每次提交也更新同路径上一版的差分基准。完整相同的文件在本次运行内可直接命中已验证的文件节点。小 chunk 的已验证原文缓存上限为 32 MiB 和 4096 项，大于 1 MiB 的段按流读取。缓存被淘汰或程序重启后，数据可以从 Prime 再次读取。报告的 `unique_chunks_decoded` 计入重新解码的次数。完成后执行全仓库 `verify`。中断后使用相同参数重跑；已提交版本按仓库映射跳过，未提交版本会重新处理。不要更改源数据库或存储文件，也不要在目标仓库插入其他快照再续跑。

导入期间会生成 JSON 和 CSV 报告，默认放在仓库目录旁边，文件名包含源数据库指纹；也可用 `--report-json` 指定 JSON 路径，CSV 使用相同文件名。报告逐版本记录 Prime ID、Anvil 快照 ID、读取的存储字节、解码字节、缓存命中、逻辑文件数/目录数/字节数、处理耗时及 MiB/s；汇总还记录 Prime 存储目录和目标仓库的文件数/逻辑体积、SQLite 快照/对象数、总耗时及体积比。中断时已完成版本的报告会保留，重跑同一源和仓库会沿用逐版本指标。源目录盘点仅读取目录项和元数据，不读取文件内容，但项目数特别多时会增加启动时间。

`history.logical_bytes_sum` 是所有导出历史版本的逻辑字节总和，`destination.logical_bytes` 是最终仓库目录内文件的逻辑体积；两者的差值/比例用于观察去重和压缩效果，不是严格同口径的磁盘分配空间测量。报告中的时间包含对应步骤的墙钟耗时，不代表独占 CPU 时间。

## 校验、测试内存与复测

逐版导入结束后，JSON 的 `run.phase` 依次记录 `source_fingerprint`、`verify` 和 `done`。以 `run.success` 和 `run.verification` 判断整库校验是否完成。导入器会显示校验阶段和对象进度。完整校验按进程可用的逻辑核数分配解码线程，同一差分家族在同一线程依次解码，保留已验证的祖先。协调线程负责 SQLite 完整性检查、目录和引用计数。`anvil-vault.exe verify REPO --memory-mib 4096` 可在已有库上单独测试。`ANVIL_VERIFY_WORKERS` 可以进一步调低校验线程数，例如在 PowerShell 设置 `$env:ANVIL_VERIFY_WORKERS = '1'`。

Windows **测试包**使用 `tools/prime_import_test_build.py` 作为打包入口。它每 5 秒向报告旁的 `*.memory.jsonl` 追加采样，并在阶段结束时向 JSON 的 `run.test_memory_bytes` 写入峰值。记录按 `import`、`verify`、PID、进程角色区分，单位为字节，包含工作集和私有提交内存。每次运行追加到同一采样文件，可用时间和 PID 区分。正式打包入口是 `tools/import_prime_backup.py`。

测试包会在每个新提交版本的 JSON `encoding_profile` 中记录区域编码线程上限、父帧读取与解码微秒数、跳过重复解码的已校验层数，以及精确 zlib 重放、差分评分和外层压缩的微秒数。多线程计时可能重叠。`*.memory.jsonl` 的 `cpu_seconds` 是进程累计 CPU 秒。同一 PID 相邻采样的 CPU 秒差值除以经过的墙钟秒数，可得平均使用的逻辑核数。

散装 blob 导入会保留最多 16,384 项原文件定位信息。首次解码父区域并核验成功后，导入器记录其完整差分链的帧校验值摘要。再次遇到这段链时，从 Prime 重读对应 blob，核对大小、Prime 哈希和 Vault 对象哈希，再解码剩余的差分层。`encoding_profile.parent_source_bytes` 是为重读父区域消耗的 Prime 存储字节，已计入 `source_storage_bytes_read`。重读以额外的源盘读取换取较少的 CPU 重建时间。pack 或缺少映射的区域使用最多 64 MiB、512 项的内存缓存。重启续跑后需要重新积累已验证的记录。

## 并行与内存

导入器自动检测操作系统分给进程的逻辑核数。可并行的完整 MCA 文件分给不同线程，批次中文件较少时，空闲线程可以提前为同一个 MCA 的独立区块计算精确 zlib 编码参数。区块预测、字典和写入顺序保持一致。普通文件按块并行编码。快照按 Prime ID 逐个提交，续跑沿用先前提交的差分基准。连续读取同一 pack 的分块会复用打开的文件，仍然检查偏移、长度、解压大小和哈希。

`--memory-mib 4096` 为导入和最终校验分别设置 4 GiB 的内存规划目标。导入默认给 MCA 原文缓存四分之一，余下空间用于工作线程。导入按每个区域编码任务 256 MiB、普通块任务 32 MiB 估算，校验按每个解码任务 192 MiB 估算，并预留 96 MiB 公共开销。可加 `--mca-cache-mib N` 单独调整导入原文缓存，例如 `--memory-mib 4096 --mca-cache-mib 512`。显式的 `--mca-cache-mib 0` 关闭这项缓存，最终校验仍使用独立的解码缓存。内存目标最低为 256 MiB，至少给缓存以外的工作留 128 MiB。一次至少推进一项工作。SQLite、压缩器、单个大任务和操作系统都会影响工作集，实际峰值可能超过目标。

单独使用 `--mca-cache-mib 1024` 可按需保留最多 1 GiB 最近编码的完整 MCA 原文。省略两项参数时，完整 MCA 原文缓存为零，并发上限采用可用核数。散装 blob 和 pack 都可命中。空间不足时淘汰最早保留的区域，超过缓存预算的文件沿原路径处理。每次复用仍核对整条 Vault 差分链的帧密封值。续跑从空缓存开始。

测试报告的 `run.memory_mib` 与 `run.mca_cache_mib` 记录设置。逐版 `encoding_profile.available_cores` 是进程可用核数，`block_workers`、`region_workers` 是调度上限，`region_batch_peak` 是最大整区域编码批次，`recipe_lanes_peak` 是单个区域使用的最大 zlib 参数计算并发数。`parent_ram_hits` 是从内存取得父区域的次数，`mca_cache_peak_bytes` 是截至该版的原文缓存峰值，`pack_file_opens` 是新打开 pack 的次数。实际 CPU 利用率可从 `*.memory.jsonl` 查看。

区域编码与解码会按当前文件和并行任务申请、释放临时内存。线性区域布局直接读取原始字节中的间隙，只在需要修改残留数据时复制模板。进程工作集还包含同时运行的解码器、编码器和 SQLite，可能随文件大小上下波动。

对旧导入做体积 A/B 时，在另一目录初始化新仓库并指定不同的报告文件。对原仓库续跑会保留已经提交的旧布局。入库的数据对象与普通备份采用同一编码规则，最终 SQLite 文件还包含导入映射、备注、索引和页分配开销。

## 测试包

Windows 测试 ZIP 包含 `anvil-vault.exe` 和 `anvil-prime-import.exe`。把两个 exe 放在同一目录，先初始化空目标仓库，再运行：

```powershell
.\anvil-vault.exe init D:\vault
.\anvil-prime-import.exe `
  --repo D:\vault `
  --source D:\prime_backup\pb_files `
  --report-json D:\reports\import.json `
  --memory-mib 4096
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
