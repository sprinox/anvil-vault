# 从 Prime Backup 导入完整历史

`tools/import_prime_backup.py` 直接读取 Prime Backup v4 SQLite 数据库及其 `blobs/`、`packs/` 数据，不调用 Prime Backup CLI，也不逐版解压到临时目录。它按 Prime 备份 ID 递增，将每版 base/delta fileset 合并成 Anvil 快照。重复内容仍会成为独立快照；Prime ID 有空洞时不会漏掉后续记录。目标是普通原生快照：时间取源 Unix 秒，备注取 `comment`，类型为 `imported`。源 ID 与 Vault ID 的对应关系只出现在导入输出及仓外 JSON/CSV 报告中；索引和发布目录不保存 PB 来源或映射。

## 前提

- 目标是已经 `init`、且没有任何快照的 Anvil Vault 仓库。导入期间停止 Anvil Vault daemon 和其他写入程序。发生并发写入时，导入器会在下一个版本拒绝继续。
- Prime Backup 使用 v4 数据库 schema。SQLite 以只读模式打开；数据库、blob 和 pack 均不会被修改。直接导入程序校验 Prime 数据库哈希方法对应的每个 blob/chunk 内容哈希及逻辑大小，再在 Anvil 仓库事务内发布快照。
- 导入前停止 Prime Backup/MCDR，并正常关闭其数据库。若 `prime_backup.db-wal` 或 `prime_backup.db-journal` 存在，工具会拒绝开始；不要在源端运行迁移、清理、整理或备份作业。
- 使用 Python 脚本时需要 Python 3 和已构建的 Anvil Vault 程序；Windows 发布包提供独立导入器 exe，不需要目标机安装 Python。两种方式都不需要 Prime Backup 程序或其依赖。损坏/缺失的 blob 或 pack、不可表示的路径及不支持的文件类型会使当前版本失败，不会发布不完整快照。

## 执行

Windows x64 从 Release 下载 `anvil-prime-import-windows-x64.zip` 并完整解压，在解压目录打开 PowerShell。目标仓库只在首次导入前初始化一次。

```powershell
.\anvil-vault.exe init 'D:\vault'
.\anvil-prime-import.exe --source 'D:\prime_backup\pb_files' --repo 'D:\vault' --memory-mib 4096
```

Linux 和 macOS 从同一 Release 下载 `import_prime_backup.py` 和对应的主程序。以 Linux x64 为例：

```sh
chmod +x ./anvil-vault-linux-x64
./anvil-vault-linux-x64 init /data/vault
python3 import_prime_backup.py --vault ./anvil-vault-linux-x64 --source /data/pb_files --repo /data/vault
```

`--source` 可指向 Prime Backup 存储根目录或其 `prime_backup.db`。导入程序直接按 DB 记录定位散装 blob 和 pack 内 chunk；对发生变化的文件，按原文件偏移串联并验证各段，再按普通备份的文件块边界和 `.mca` 编码规则入库。每次提交也更新同路径上一版的差分基准。完整相同的文件在本次运行内可直接命中已验证的文件节点。小 chunk 的已验证原文缓存上限为 32 MiB 和 4096 项，大于 1 MiB 的段按流读取。缓存被淘汰或程序重启后，数据可以从 Prime 再次读取。报告的 `unique_chunks_decoded` 计入重新解码的次数。完成后执行全仓库 `verify`。中断后使用相同参数重跑；核对仓外断点与原生快照记录后跳过已发布版本，未提交版本会重新处理。不要更改源数据库或存储文件，也不要在目标仓库插入其他快照再续跑。

导入期间会生成 JSON 和 CSV 报告，默认放在仓库目录旁边，文件名包含源数据库指纹；也可用 `--report-json` 指定 JSON 路径，CSV 使用相同文件名。报告逐版本记录 Prime ID、Anvil 快照 ID、读取的存储字节、解码字节、缓存命中、逻辑文件数/目录数/字节数、处理耗时及 MiB/s；汇总还记录 Prime 存储目录和目标仓库的文件数/逻辑体积、SQLite 快照/对象数、总耗时及体积比。中断时已完成版本的报告会保留，重跑同一源和仓库会沿用逐版本指标。源目录盘点仅读取目录项和元数据，不读取文件内容，但项目数特别多时会增加启动时间。

`history.logical_bytes_sum` 是所有导出历史版本的逻辑字节总和，`destination.logical_bytes` 是最终仓库目录内文件的逻辑体积；两者的差值/比例用于观察去重和压缩效果，不是严格同口径的磁盘分配空间测量。报告中的时间包含对应步骤的墙钟耗时，不代表独占 CPU 时间。

## 校验、测试内存与复测

逐版导入结束后，JSON 的 `run.phase` 依次记录 `source_fingerprint`、`verify` 和 `done`。以 `run.success` 和 `run.verification` 判断整库校验是否完成。导入器会显示校验阶段和对象进度。完整校验按进程可用的逻辑核数分配解码线程，同一差分家族在同一线程依次解码，保留已验证的祖先。协调线程负责 SQLite 完整性检查、目录和引用计数。`anvil-vault.exe verify REPO --memory-mib 4096` 可在已有库上单独测试。`ANVIL_VERIFY_WORKERS` 可以进一步调低校验线程数，例如在 PowerShell 设置 `$env:ANVIL_VERIFY_WORKERS = '1'`。

Windows **测试包**使用 `tools/prime_import_test_build.py` 作为打包入口。它每 5 秒向报告旁的 `*.memory.jsonl` 追加采样，并在阶段结束时向 JSON 的 `run.test_memory_bytes` 写入峰值。记录按 `import`、`verify`、PID、进程角色区分，单位为字节，包含工作集和私有提交内存。每次运行追加到同一采样文件，可用时间和 PID 区分。正式打包入口是 `tools/import_prime_backup.py`。

测试包会在每个新提交版本的 JSON `encoding_profile` 中记录区域编码线程上限、父帧读取与解码微秒数、跳过重复解码的已校验层数，以及精确 zlib 重放、差分评分和外层压缩的微秒数。多线程计时可能重叠。`*.memory.jsonl` 的 `cpu_seconds` 是进程累计 CPU 秒。同一 PID 相邻采样的 CPU 秒差值除以经过的墙钟秒数，可得平均使用的逻辑核数。

散装 blob 导入会保留最多 16,384 项原文件定位信息。首次解码父区域并核验成功后，导入器记录其完整差分链的帧校验值摘要。再次遇到这段链时，从 Prime 重读对应 blob，核对大小、Prime 哈希和 Vault 对象哈希，再解码剩余的差分层。`encoding_profile.parent_source_bytes` 是为重读父区域消耗的 Prime 存储字节，已计入 `source_storage_bytes_read`。重读以额外的源盘读取换取较少的 CPU 重建时间。pack 或缺少映射的区域使用最多 64 MiB、512 项的内存缓存。重启续跑后需要重新积累已验证的记录。

## 并行与内存

导入器自动检测进程可用的逻辑核数。PB 导入和原生备份使用同一 MCA 编码队列：第二个新区域就绪后，前一个区域即可开始编码。批次最后一个区域可使用剩余的精确 zlib 配方线程；只有一个区域时，它可使用整个配方线程预算。普通文件按块编码；与已有区域任务重叠时，会调低块并发。写入仍由主线程按原批次和顺序执行。PB 父区域定位表在批次使用期间只读，到快照末尾才更新。此调整不改变区块预测、压缩参数、父链认证、失败回滚或 Java 的完成通知时机。

源端最多缓存 8 个 PB 分卷句柄，交错读卷时按最近使用顺序淘汰。此上限与 32 MiB 的已验证 chunk 原文缓存独立。分卷始终由导入主线程定位和读取；大 chunk 流读至结束并验证后才定位下一段。缓存命中不改变检查规则：首次解码仍检查分卷边界、解压长度及内容哈希；已验证的 chunk 命中仍检查声明的原文大小。仍须在 PB 完全离线时导入。

### 分阶段计时

打开 `ANVIL_STATS=1` 后，每版新导入的 `encoding_profile` 有下列微秒计数；续跑跳过的版本没有新采样。报告同时记录仓库配置的 `zstd_level`、`zstd_region_level`、`lzma2_preset`、`lzma2_region_preset`，方便对照两次导入；记录等级并不表示该版用到了所有编码路径。使用 `processing_seconds` 看总墙钟，**不能把各项直接相加**。

| 指标 | 测量范围 |
|---|---|
| `pb_fileset_us` | 主线程读取、合并该版本的 base/delta fileset。 |
| `pb_input_us` | 主线程准备源 reader（含 pack 绑定查询）、读取、解压及校验新的 PB blob。包含 chunk 缓存命中时的拷贝；不含 Vault 编码或工作线程重读 loose 父区域。 |
| `region_wait_us` | 主线程等待 MCA 编码结果的累计墙钟，包含满窗和快照末尾排空。工作线程同时运行。 |
| `region_full_wait_us` / `region_head_blocked_us` | 前者只计满窗时等待编码结果的时间，后者只计其中已有后序结果、仍需等待的区间。 |
| `region_lookaheads` | 队首仍在编码时，协调线程利用后续已完成的小帧让出一个编码名额的次数。 |
| `score_repeat_skips` | 中段与先前非 XOR 候选完全相同，省去的 Zstd 评分次数。 |
| `pack_write_us` | 主线程向 Vault 分卷写记录头与帧内容的两次写操作。不含打开文件、SQLite 索引和提交时的同步。 |
| `commit_us` | 该次导入从写快照元数据、持久化仓外断点到分卷同步和发布目录镜像完成的墙钟；不包括导入结束后的全库 `verify`。旧版直接导入未计这一项，旧报告中的零不代表提交免费。 |

对在线备份，进程计数另有 `live_capture_us`（读取到独立缓冲、必要时复读）及 `source_recheck_us`（提交前的跟踪和路径复核，属于原生 `commit_us` 的子阶段）。PB 源不运行 Java 在线目录复核。Windows 新旧版的同源对照见[导入与备份基准](benchmarks/import-backup-pipeline.md)。

`--memory-mib 4096` 为导入和最终校验分别设置 4 GiB 的内存规划目标。导入默认给 MCA 原文缓存四分之一，余下空间用于工作线程。导入按 [Zstd 等级](CLI.md#压缩和内存)调整并行度：默认每个区域编码任务按 320 MiB、普通块任务按 64 MiB 估算；在支持的等级范围内分别为 256–384 MiB 和 32–64 MiB，校验按每个解码任务 192 MiB 估算，并预留 96 MiB 公共开销。可加 `--mca-cache-mib N` 单独调整导入原文缓存，例如 `--memory-mib 4096 --mca-cache-mib 512`。显式的 `--mca-cache-mib 0` 关闭这项缓存，最终校验仍使用独立的解码缓存。内存目标最低为 256 MiB，至少给缓存以外的工作留 128 MiB。一次至少推进一项工作。SQLite、压缩器、单个大任务和操作系统都会影响工作集，实际峰值可能超过目标。

单独使用 `--mca-cache-mib 1024` 可按需保留最多 1 GiB 最近编码的完整 MCA 原文。省略两项参数时，完整 MCA 原文缓存为零，并发上限采用可用核数。散装 blob 和 pack 都可命中。空间不足时淘汰最早保留的区域，超过缓存预算的文件沿原路径处理。每次复用仍核对整条 Vault 差分链的帧密封值。续跑从空缓存开始。

测试报告的 `run.memory_mib` 与 `run.mca_cache_mib` 记录设置。逐版 `encoding_profile.available_cores` 是进程可用核数，`block_workers`、`region_workers` 是调度上限，`region_batch_peak` 是单次观察到的最多待提交区域数，含正在编码和已完成的区域。多线程时最多额外保留两个各不超过 2 MiB 的已完成帧，按原顺序写分卷。`region_workers` 仍限制同时编码的区域数，`recipe_lanes_peak` 是单个区域使用的最大 zlib 参数计算并发数。`parent_ram_hits` 是从内存取得父区域的次数，`mca_cache_peak_bytes` 是截至该版的原文缓存峰值，`pack_file_opens` 是新打开 pack 的次数。实际 CPU 利用率可从 `*.memory.jsonl` 查看。

区域编码与解码会按当前文件和并行任务申请、释放临时内存。线性区域布局直接读取原始字节中的间隙，只在需要修改残留数据时复制模板。进程工作集还包含同时运行的解码器、编码器和 SQLite，可能随文件大小上下波动。

对旧导入做体积 A/B 时，在另一目录初始化新仓库并指定不同的报告文件。对原仓库续跑会保留已经提交的旧布局。入库的数据对象与普通备份采用同一编码规则，最终 SQLite 文件还包含原生快照元数据、索引和页分配开销。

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

### 中断、续传和移交

导入只用于初始化**从未发布过快照**的新仓库。每版通过与普通备份相同的发布函数写入；查询直接用 `list` 或 `snapshot-info REPO ID`，不需要 Prime 数据库。如果要查 PB #9 对应哪个 Vault ID，看报告 `snapshots` 中的 `prime_backup_id`、`snapshot_id`。编号不要求相同。

导入器在**目标旁边**原子替换一个固定大小的断点文件。例如目标为 `D:\vault`，断点就是 `D:\vault.prime-import-state`，父目录必须可写。它不存文件内容，也不逐版增添文件。断点包含 PB 数据库指纹、规范目标路径摘要、当前版本序号，以及发布前后两个原生快照序列摘要。每个摘要覆盖此前所有快照的编号、时间、根键、类型和备注。JSON/CSV 是报告，不作为提交凭据。

- 导入中请保持 PB 静止、保留断点，不要移动目标或增删快照。续传时在独占锁下检查原生编号高水位和连续快照的封签，只扫一遍元数据，不重新解码已发布版本。若匹配发布前状态则重做该版；匹配发布后状态则跳过，即便报告还没写出也不会重复插入。
- 若进程恰好退出在 SQLite 提交与目录发布之间，按正常 v3 流程执行 `rebuild-index` 后再续跑，由 `CURRENT.avc` 决定已发布的快照。断点缺失、损坏、指纹不符或快照历史改变时，不向已用仓库猜测性追加；如需重新导入，另行 `init` 新目标。删光快照也不是新目标。
- 导入并验证完成后，可以移走 PB、删除断点和报告。原生仓库可独立恢复、校验、重建索引、删除快照、压实和继续普通备份。只有还想对同一次任务执行续跑时才需保留断点；审计源编号时才需保留报告。

目标必须是新版 `init` 的 v3 原生分卷仓库。旧测试仓库不支持，不做原地迁移。

## 保留边界

- Prime Backup 的 `timestamp` 秒部分会保留；纳秒部分会截断，因为当前 Anvil Vault 快照格式的 `created` 字段以 Unix 秒为单位。快照顺序按 Prime Backup ID，而不是时间排序；两者不一致时 `list` 仍按 Anvil Vault ID 展示。
- 新读取的 blob/chunk 会按 PB 哈希和大小核对。报告中的 `imported` 指本版已发布，`resumed` 指断点确认此前已发布；两者均返回 `reachable_content_reverified=false`，不是对复用对象的逐版重解码。导入器在全部提交后还会校验整个仓库，校验成功才标记本次运行成功。符号链接、特殊文件、目标平台无法表示的名称及 ACL、所有者、权限位等不属于 Anvil 当前恢复格式，不能保证迁移保留。
- 每个快照和下一版使用的 `.mca` 差分基准在同一 SQLite 事务里提交。Prime 数据库指纹不一致时拒绝续跑；blob/chunk 内容则按数据库中的哈希逐项校验，不对整个存储目录预先做一遍全量散列。

## 目录深度与重建校验

Vault 快照根为第 0 层，最多 128 层具名子目录；文件和目录分页索引不额外计层。PB 中的 `world` 如为目标目录，则本身就是第 1 层。显式空目录和由文件路径隐含的父目录采用同一限制。超限只中止当前源版本（含错误版本号与路径），此前已发布的版本可照常恢复，不会发布失败版本。

`verify` 除校验对象内容和引用外，还检查每个快照根的目录深度，并指出超限快照号与实际深度。`rebuild-index` 使用同一校验，存在超限树时不安装临时索引，不会静默跳过该快照。不要为消除告警直接删除唯一副本。保留独立的 PB 原件，用 PB 从原件导出并核对所需文件，整理层级后再备份。第 128 层目录中的普通文件可以正常使用 `restore --durable`。文件系统自己的路径、名称和空间限制仍独立适用。
