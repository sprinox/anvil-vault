# Anvil Vault v3 人工审查手册

审查一次备份，可以挑一个在两次保存之间移动过扇区的 `r.0.0.mca`，从快照根找到它的内容键，从索引定位分卷，再沿父键还原最后一个字节。本文按这条路径解释当前写端、读端及故障恢复。运维命令和已有容量实测见[仓库操作说明](ARCHIVE.md)，Java 请求格式见[服务协议](SERVICE.md)。

## 1. 从快照定位到字节

```text
snapshots.root ──► 目录页 ──名称──► 文件页 ──顺序──► DATA
                    │                               │
                    └──名称──► 小文件或整区 DATA     └──差分时──► 父 DATA
                                      │
                         objects.key → objects.id = frames.id
                                      │
                            frames.pack / pos / len
                                      ▼
                            packs/<16位十六进制编号>.avp
```

`store::digest` 计算 `BLAKE3("AV1:object" || kind:u8 || 原始字节)`。路径属于目录页。相同类型和内容的对象即使位于两个路径、属于两个快照，也能共用一帧。改名通常只改变目录页。同一内容可以有多种编码，写入命中已有键时复用现存表示。恢复从快照记录的根出发，依次读取对象，不依赖备份当天的世界目录或 Prime 源。[对象写入](../src/store.rs) · [清单树](../src/tree.rs) · [恢复](../src/restore.rs)

| `objects.kind` | 解释清单字节的方式 | 允许的子类型 |
|---|---|---|
| 0 `DATA` | 文件原字节、普通文件的一块或一个完整区域 | 无清单子项。差分帧另有直接父 DATA |
| 1 `FILE` | 按文件顺序排列的 32 字节块键 | DATA |
| 2 `FILE_INDEX` | 按顺序排列的下一层页键 | FILE、FILE_INDEX |
| 3 `DIR` | 重复的“小端 u16 名称字节数、UTF-8 名称、32 字节键” | 任一合法类型 |
| 4 `DIR_INDEX` | 目录过大时分层，页内只有键 | DIR、DIR_INDEX |

每页最多 128 项。快照根必须是目录类型。单块文件可直接挂在目录项下。检查共享时按**直接入边的出现次数**计数。例如 A、B 两个快照指向同一个根 R，R 的 `refs` 加二，R 内名为 x、y 的两项都指向 D，D 的 `refs` 也加二。新增第三个指向 R 的快照，只给 R 加一。内容键带类型，目录页与碰巧具有相同字节的数据可分别验证。[`children`、`legal_edge`、`Builder`](../src/tree.rs) · [`put_page`、`publish_at_with_metadata`](../src/store.rs)

## 2. `vault.db` 数据字典

新建仓库和重建临时索引执行同一份 [schema.sql](../src/schema.sql)。`application_id=0x41564c54`、`user_version=301`。打开已有仓库时检查这两个值、`journal_mode=delete` 及目录与索引的一致性。连接启用外键。新索引页大小 2048 字节。页大小与底层文件系统分配单位是两项独立设置。[`initialize_index`、`open`](../src/store.rs)

| 表 | 列、键与约束 | 在恢复或重建时如何使用 |
|---|---|---|
| `objects` | `id` 自增整型主键。`key` 唯一、32 字节。`refs >= 0`。`kind` 为 0…4 | `id/key/kind` 读自分卷头。重建把 `refs` 从零起算。部分索引 `unused(id) WHERE refs=0` 用于回收 |
| `frames` | `id` 为主键，同时引用 `objects.id`，删除对象会级联删除帧行。`size` 为原长，`codec` 为外层编码，`inner_size` 为外层解压后的预期长度，`seal` 为 32 字节帧校验值。`pack` 引用 `packs.id`，`pos` 为头起点，`len` 为载荷长度。`base` 允许 NULL | 读端验证 `pos+70+len` 在登记的卷长以内，核对物理帧的身份、编码、长度、父键和封签。索引 `frame_pack(pack,pos)` 支持按卷定位。`base` 来自差分载荷前 32 字节，独立帧为 NULL。依赖完整性由程序核验 |
| `packs` | `id` 自增整型主键。`bytes >= 0` 为已登记的卷长度，含帧头 | 目录文件记录卷号及其已提交前缀长度。盘上文件可能有未发布的尾巴，也可能在已提交前缀内留有刚删除的死帧 |
| `snapshots` | `id` 自增整型主键。`created` 为 Unix 秒。`root` 引用 `objects.key`。`seal` 绑定编号、时间、根。`kind`、`note` 另由 `metadata_seal` 和上述身份一起校验。索引 `snapshot_roots(root)` | 从已发布目录恢复编号、时间、根、类型和备注，然后重算两道封签。备注上限 4096 个 UTF-8 字节。读端认识 `automatic`、`manual`、`rollback-protection`、`imported`，主动备份接口接受前两种 |
| `hints` | `path` 为文本主键，`root` 为该相对路径之前使用的文件节点键。无外键 | 选择先前文件块或整区作为预测候选。候选可能已回收，使用时重新查询。提示不增加 `refs`，重建后为空 |
| `service_receipts` | `request` 为文本主键，`result` 为非空值列，内容取决于操作，例如快照号、删除数 | 与相应仓库变更进入同一代目录。服务重启时可以通过实例和请求号确认已经发布的结果。回滚前保护备份使用单独的 `:protection` 后缀 |

`objects`、`frames`、`packs` 和 `snapshots`使用 `STRICT`。`hints` 和回执表使用 `WITHOUT ROWID`。SQLite 的 `sqlite_sequence` 记录 `objects/packs/snapshots` 自增高水位，目录同时收录这三项，因此重建时即使最高编号已删除，也能保留分配历史。`temp.scan`、`prior`、`dirty_packs`、`tally` 等是连接内的工作表。清单边编码在对象载荷中，单靠表之间的 JOIN 无法还原完整文件树或验证 `refs`。[导入检查](../src/prime_import.rs) · [目录采集和重建](../src/volume.rs) · [引用审计](../src/maintenance.rs)

### 服务队列与操作回执

`service-v2.db` 保存后台任务，即使等待中的任务尚未产生任何世界快照也可查询。`settings(k PRIMARY KEY,v)` 保存实例 ID、世界路径、接单状态及回滚切换意图。`jobs(seq PRIMARY KEY, req UNIQUE, op, dep, state, result)` 按 `seq` 领取，`dep` 可空，非空时引用已有的 `jobs.req`。轮到任务时前置操作未处于 `done` 会进入 `skipped`。部分索引 `waiting` 面向 `queued` 行。`world_jobs(req PRIMARY KEY, released)` 引用队列请求，`released` 取 0 或 1，对 `released=0` 的唯一索引限制同时只有一项未释放的世界操作。[队列表和领取](../src/daemon/queue.rs) · [实例与释放协议](../src/daemon/peer.rs)

在线备份由 Java 完成 `save-off`、`save-all flush` 并等待写入结束，再提交 `saved`。收到成功、执行 `save-on` 后释放请求。回滚由管理端先停服，再提交 `stopped`。Rust 严格备份现有世界，将保护快照连同回执发布，再恢复目标至临时目录、记录切换意图、依次改名。两次改名之间宕机时须判定哪个目录应成为正式世界，单凭保护快照号不能授权重启。重建 `vault.db` 可以恢复仓库回执，服务队列及待处置的切换状态须从原服务文件保留。[`reconcile` 和回滚执行](../src/daemon/mod.rs) · [Java 行为约定](SERVICE.md)

## 3. 磁盘记录、发布和索引损坏

卷文件上限为 64 MiB。不同备份向尾卷紧接着追加记录，小对象共享卷，不产生每对象一个 inode 或一份 4 KiB 填充。除载荷外，每帧固定花费 70 字节和相应索引行。索引、目录、临时文件及文件系统分配仍有各自的开销。[`header`、`record`、`place`](../src/volume.rs)

| 卷头字节区间（左闭右开） | 内容 |
|---|---|
| `[0,8)`、`[8,40)` | 小端 i64 对象 ID、32 字节对象键 |
| `[40,41)`、`[41,42)` | 对象种类、外层帧编码，各占 1 字节 |
| `[42,46)`、`[46,50)`、`[50,54)` | 小端 u32 原长、中间长度、载荷长度 |
| `[54,70)` | 对头前 54 字节和实际载荷计算 BLAKE3，截取前 16 字节 |
| `[70,70+len)` | 完整编码载荷，差分帧在此处带父键 |

分卷头的截断哈希用于独立扫描。索引的完整 `frame_seal` 对域 `AV1:frame`、对象键、原长、编码、中间长度和载荷计算 BLAKE3。完整解码还要用原始字节重算对象键。前两者能查出记录及索引的多种损坏，最后一步能查出封签相符但解码结果错误的帧。这些无密钥校验面向损坏检测。持有整个仓库写权限的一方也能重算它们。[`read`](../src/volume.rs) · [`frame_seal`、`decode_full`、`replay_deltas`](../src/store.rs)

`CURRENT.avc` 决定已发布的一代。布局为 8 字节 `AVCAT3N1`、32 字节压缩数据哈希、Zstd 压缩的 bincode 目录，解压上限 256 MiB。目录保存卷长、快照元数据、回执、高水位。`MIRROR.avc` 保存同代目录副本。每次提交都重写目录，快照和回执的增长也会增加单次提交成本。[`Catalog`、`commit`](../src/volume.rs)

| 中断位置 | 哪一代有效 | 审查时应观察到的行为 |
|---|---|---|
| 正在追加卷，或已同步脏卷及卷目录、准备好两份临时目录，SQLite 尚未提交 | 旧 CURRENT | 残余尾部和孤卷没有发布。清理前先检查所有需要的前缀存在 |
| SQLite 已提交，尚未替换 CURRENT | 旧 CURRENT | 常规打开检测到目录元数据不一致时拒绝。`rebuild-index` 按旧长度和根重建，以免提前承认新增快照或删除 |
| CURRENT 已替换，MIRROR 尚未替换 | 新 CURRENT | 新快照或删除已经生效。旧镜像不能单独证明旧代有效 |
| 新目录已发布，旧卷尚未移除 | 新 CURRENT | 可能暂时多占空间。`compact` 可继续清理，禁止按文件日期挑选分卷 |

**重建顺序。** 独占 `vault.lock` → 校验目录 → 在临时索引中仅扫描所列卷的已提交前缀 → 恢复目录元数据并给快照根计数 → 按 ID 从大到小累计清单与差分边 → 移除不可达行 → 完整 `verify` 并比对重建目录 → 替换索引、发布目录和镜像、处理未发布文件。倒序遍历成立的前提是子对象、差分父对象先于引用者创建。重建会拒绝缺失依赖和逆序边。扫描如遇同一键删除后重新写入，会优先保留较大的对象 ID。[`scan_packs`、`restore_metadata`、`rebuild`](../src/volume.rs)

**恢复边界。** `vault.db` 整个丢失，只要 CURRENT 和必要的分卷完整，就能重建。若 CURRENT 读不出，代码必须能把 MIRROR 与现有索引采集出的目录逐项交叉确认。二者不能确认就停止。卷内载荷只存一份，共用该帧的快照都会受帧损坏影响。健康索引下，单快照恢复只读取自身依赖，而完整重建会扫描目录列出的所有前缀，任何一处坏记录都可能阻止重建。独立外部副本须来自静止仓库或同一文件系统快照。仅复制 `vault.db` 无法还原世界。[外部备份操作](ARCHIVE.md)

## 4. MCA 写入与还原

### 4.1 文件如何分流

1. 先按输入规模和配置确定工作预算。整区候选须满足 `region_workers > 0`、启用 MCA 预处理、压缩模式允许、扩展名忽略大小写等于 `mca`、文件介于 8192 字节和 16 MiB（含两端）。因此一个很小的测试世界可以全走普通分块。常规备份和直接导入调用同一候选判定。[`region_eligible`](../src/backup.rs) · [`fit`](../src/codec.rs) · [导入文件写端](../src/prime_import.rs)
2. 对候选整区按原字节计算 DATA 键，查已有对象和本批待写对象。新内容进入 `Region::ranges`。它读取前 4096 字节的 1024 个大端位置项。零项表示空槽，非零项的高 24 位是起始扇区，低 8 位是扇区数。扇区 0、1 属于头。每个活跃记录的 4 字节大端长度包括随后 1 字节压缩类型，实际载荷从 `start+5` 至 `start+4+length`。检查长度、文件边界和分配重叠。文件尾允许省去未使用的扇区，实际载荷必须完整。[`region_bytes`](../src/backup.rs) · [`Region::ranges`](../src/region/mod.rs)
3. 不满足候选条件或新内容的布局不合法，便按原字节分成至多 256 KiB 的普通块。块内仍可尝试可逆压缩。布局合法但某个槽的压缩流损坏、类型未知或解压超限时，可以单独保留该槽的压缩载荷。因此 `.mca` 中的坏字节也属于应恢复的内容。源文件读取错误、读取中途变长或缩短、父帧校验错误则按错误处理。[块和整区备份](../src/backup.rs) · [帧编码](../src/codec.rs)

### 4.2 如何区分四种编号

`objects.kind=0` 表示 DATA。一个 DATA 帧的 `frames.codec` 决定如何解出原字节。若有区域预处理，帧内还有五字节 `AMCPn` 标记。MCA 文件内每个槽自己的第 5 个描述字节则来自游戏文件，值 2 才尝试 zlib 配方。这四处的同一个数字有不同意义。[外层分派](../src/codec.rs) · [内层分派](../src/region/preprocess.rs)

| `frames.codec` | 载荷 | 恢复所需父对象 |
|---|---|---|
| 0 / 1 / 2 | 普通块或清单原样 / Zstd / LZMA2 | 无 |
| 5 / 6 | 块内精确 zlib 变换，再用 Zstd / LZMA2 | 无 |
| 8 | 32 字节完整基块键 + Zstd 压缩的逐字节 XOR，基块较短时视作零扩展 | 一个独立普通 DATA 基块 |
| 9 / 10 | 独立 AMCP，外层 Zstd / LZMA2 | 无 |
| 11 / 12 | 32 字节直接父区域键 + AMCP 差分，外层 Zstd / LZMA2 | 上一层 DATA，可继续追到独立区域 |
| 13 / 14 | 整区原样 / 直接 Zstd | 无 |

普通块从同路径先前文件的块位置找候选。若该旧块已作差分，`anchor` 找到它的完整基块。含 32 字节键的差分体积小于原长的 `1/16` 时直接采用，否则比较 `差分长度 + 64 < 完整编码长度 × 3/4`（实现按整数运算）。区域写端先用可用父区生成 AMCP，将外层压缩长度加父键成本与原长比较。收益不足或内层过滤器不能产出表示时，再尝试直接 Zstd，按是否小于原长选择 14 或 13。Zstd 模式下，无父区、8–32 KiB 且最多一个已分配槽的独立 MCA 还会用等级 1 直接试压原始字节，按两种实际载荷长度选小者。[源码版本核对与实测](benchmarks/guardian-zlib-20261203.md) 给定父区时，写端无需同时做一次无父 AMCP 全量试压。选择结果是局部启发式。[`encode_with_base`、`Frame::region`](../src/codec.rs) · [`anchor`、`read_for_extension`](../src/store.rs)

### 4.3 整区分成哪些字节

| 区域 | 新版与父版如何对齐 | 还原动作 |
|---|---|---|
| 8192 字节文件头（位置表和时间戳表各 4096） | 同一物理偏移，没有父字节视作零 | 解包布局并逐字节 XOR，先恢复出新版槽位置 |
| 活跃槽的 5 字节描述符 | **同一个逻辑槽号**，即使它已换扇区。没有父槽时取五个零 | 按槽号顺序消费描述符差值，放到新版位置表指定的物理偏移 |
| 活跃槽压缩载荷 | 依槽号取父载荷或各类预测，见下节 | 按新版长度边界复原并写回各自的范围 |
| 其余所有字节 | 按新版活跃范围的**物理偏移**排序，收集间隙、扇区填充和文件尾。与父文件在相同偏移的字节 XOR | 按恢复后的头和描述符重新计算 gaps，逐段回填。即使内容是旧流、非零填充或截短的末扇区，也须恢复原字节 |

头与间隙可存稠密数组，也可每 64 字节用位图指示非零块。解码器检查位图、长度及数据消费情况。描述符重组后再次调用 `Region::ranges`。槽号提供跨版本预测位置，物理偏移保证非活跃区域原样回放。[`LinearLayout::pack/unpack`、`gaps`](../src/region/preprocess/linear.rs) · [`Layout`、`Lanes`](../src/region/preprocess.rs)

### 4.4 活跃槽的差分决策

1. **`Same`**。父版同槽的压缩载荷与新载荷逐字节相同时，直接引用该载荷。描述符已在上一步独立编码，即使压缩类型字节发生变化也可以复原。`Same` 不更新相邻槽预测缓冲区。
2. **精确 zlib 配方**。其余槽只有类型为 2 才试算。要求解压完全消费输入、整区路径单槽解压至多 8 MiB。按 zlib 头部 FLEVEL 分组试等级 `1,0` / `3,2,4,5` / `6` / `9,7,8`，只在重压出的**完整字节串**与原载荷相等时接受。普通块内变换另受剩余空间和 512 KiB 的较小预算约束。无法证明可逆的槽使用 `Stored`，原载荷进入 opaque 列，邻居缓冲不动。[`exact_recipe`、`encode_records`](../src/region/mod.rs) · [块内 `recipe`、`transform`](../src/codec.rs)
3. **无同槽父数据且可拆字段**。从符合解析条件的新 NBT 中抽出光照、生物群系、调色板及地形数组等字段。字段池按分类和哈希寻找相同字节，并再比较内容。计划记录壳中的原字节间隔及字段位置。恢复时把池中原字节按顺序拼回壳，保留原有排列。池受总量和条目数限制，不能采用时继续通用预测。[字段池与拼接](../src/region/preprocess/fields.rs) · [字段识别](../src/region/preprocess/nbt.rs)
4. **同槽时间字段编辑**。有可解压的父槽且新旧等长时，检查全部差异是否落在 `LastUpdate`、`InhabitedTime` 标签标记后各 8 字节的大端 long 中。符合条件，按偏移记录有符号环绕差值。恢复根据父版标记、范围及编辑数检查，随后按配方重压。这是对字节位置的预测，不要求把整棵 NBT 树重新序列化。[`detect`、`apply`](../src/region/preprocess/times.rs)
5. **通用 `Recipe`**。以 `Empty`（空串）、`Neighbor`（最近一次更新的预测缓冲）、`Temporal`（父版同槽解压后的字节）为基准。记录共同前缀、后缀的长度和新版中段。非空基准可尝试中段原样或与基准中段 XOR，用 Zstd 1 级估算中段成本，严格变小才换候选。可用父槽时另试 `TemporalSpans`。编码器按父串每 16 字节建立 8 字节采样，扩展匹配，保留足够长的复制段。每条 `(gap,offset,len)` 先从字面量列消费 `gap` 字节，再从父原文 `offset` 处复制 `len` 字节。末尾附上剩余字面量。采用 spans 前再比较两种**序列化记录**的试压大小。[`Patch`、`encode_records`、`restore_slots`](../src/region/mod.rs) · [区间复制](../src/region/spans.rs)
6. **升级时的调色板换序**。时间编辑未命中时，用 `DataVersion` 标记做快速筛选，再从新旧 NBT 根确认版本号上升。按有符号区段 `Y` 配对，按方块 `Name` 和排序后的 `Properties` 匹配状态。只有映射一一对应、预测的打包数组与目标逐字节相等的区段才参与。编码器在父 NBT 的临时副本上替换这些数组，用同一个多段复制算法生成候选，再将映射和复制开销一并计分。解码按父数组偏移应用映射，只改有效索引，保留大端 long 的填充位。调色板和其余 NBT 仍由复制指令和字面量还原。[实现及回归](../src/region/preprocess/nbt/palette.rs)
7. **并发和顺序**。配方试算可由多个工作线程执行。控制记录、字段池编号和邻居缓冲按槽号推进。`Recipe`、普通或调色板多段复制、字段和时间编辑都以重建的目标原文更新邻居缓冲。控制、字面量、XOR、原压缩载荷分列后统一压缩。[槽级编码和恢复](../src/region/mod.rs) · [帧封装](../src/region/preprocess.rs)

**空闲扇区**。先按目标间隙的物理偏移与父文件比较。相同载荷直接通过布局 XOR 抵消。其余完整的旧 zlib 流先验精确重压，再按坐标匹配当前活跃槽。地形读 `xPos/zPos`，实体读根 `Position` 二元整数数组及 `Entities` 列表，预测要求新旧类型和完整坐标都相同。以活跃槽 NBT 作 Zstd 字典，差分大小加 24 字节小于原压缩载荷时抽出记录。用父文件同位置的字节占位，越过父 EOF 后补零。解码先还原活跃槽，再验占位并写回原流。残缺流、未知结构及其余间隙仍走原有物理布局。[残留扇区](../src/region/preprocess/stale.rs)

独立帧抽出实体残留时，会另外用原实体间隙布局、同一组活跃槽及字段池生成候选。外层按用户配置压缩两者，保留较小的一份，平局优先原布局。这样只需做一遍活跃槽的精确 zlib 试算。[外层选择](../src/codec.rs)

`AMCP3` 写线性布局，`AMCP4` 写字段池，`AMCP5` 写时间编辑或独立地形残留。父区域残留、实体残留、调色板复制触发 `AMCP6`。四种内层标记都用于 v3 仓库。磁盘枚举编号及字段顺序固定，读端拒绝不支持的标记和控制记录。校验包括内层 64 MiB 上限、父原文哈希、各列消耗、重压槽长度、最终整区长度和哈希，外层再核对 DATA 内容键。[磁盘格式](ARCHIVE.md#整区-mca-的内层帧) · [解码](../src/region/preprocess.rs)

### 4.5 一次槽迁移的完整例子

取槽 0，第一版放在扇区 2，第二版搬到扇区 3，`LastUpdate` 从 100 变为 101。文件末尾有 9 个额外字节，扇区 2 的填充处有 `0xfc`。写端先保存新版头的定位差值，以**旧槽 0**的描述符预测新描述符。新槽载荷不同，若精确 zlib 检查及时间编辑检查均通过，就记录时间差 `+1` 和重压等级。旧扇区成为间隙，其实际字节按新版物理位置保存。解码时先恢复位置表，再将新载荷写入扇区 3，并还原扇区 2 和文件尾。检验等式是两份完整文件每个字节相等。单独检查游戏能读区块会漏掉填充和文件尾。定向回归覆盖四种标记、错误父区、跨父 EOF 的残留及损坏占位。[槽位搬移](../src/region/preprocess.rs) · [残留回归](../src/region/preprocess/predictive_tests.rs)

### 4.6 差分链、读放大与删除

同路径的 `hints` 提供候选父区。`read_for_extension` 先沿索引预算检查候选链，再读实际封签帧。最多允许 **12 次区域差分**。例如 `R0(独立) → R1 → … → R12`，恢复 `R12` 最多涉及 13 帧，编码下一版要重新起一条链。父链已编码载荷累计超过 32 MiB 也会放弃延长，这个阈值用于写端选父。解码从独立基帧向新版重放，每一步校验新内容键。父区缓存的认证信息绑定整条链。从离线 Prime 来源读回父字节时也要核对来源字节和相应链的认证记录。[`DecodeJob`、`RegionParents`](../src/store.rs) · [`LooseParents`](../src/prime_import.rs)

删除快照一时，假设新快照二的区域 B 仍以区域 A 为父，A 的 `refs` 只减去旧文件树那一条边，B→A 的入边仍在。删除按区间汇总根、逐级减少清单子项及直接差分父的计数，只回收 `refs=0` 的对象。无存活帧的整卷发布后移除；删除不搬迁混合卷。`space` 报告待回收帧字节，维护窗口使用 `compact` 逐帧复制存活数据到其他卷，回读新位置，发布后才移除旧卷。最后的 `VACUUM` 还需要额外索引临时空间。[删除和整理](ARCHIVE.md#删除和整理) · [`delete_request`](../src/maintenance.rs) · [`finish_delete`、`reclaim_mixed`、`compact`](../src/volume.rs)

## 5. 审查者可执行的检查

### 5.1 只读 SQL

在静止的测试仓库上用 `sqlite3 -readonly REPO/vault.db` 执行。第一组展示快照和分卷空间，第二组专查边界及差分关系。已发布的正常仓库中，标为“应无行”的查询应返回空集。

```sql
SELECT id, datetime(created, 'unixepoch') AS utc, kind, note, hex(root) AS root_key
FROM snapshots ORDER BY id;

-- packs.bytes 是目录记录的前缀长度。差值是这个前缀内可通过搬迁回收的字节。
SELECT p.id, p.bytes AS published, count(f.id) AS live_frames,
       coalesce(sum(70 + f.len), 0) AS live_bytes,
       p.bytes - coalesce(sum(70 + f.len), 0) AS dead_bytes
FROM packs p LEFT JOIN frames f ON f.pack=p.id GROUP BY p.id ORDER BY p.id;

-- 水位可能高于当前最大 id，尤其是在删除及重建之后。
SELECT name,seq FROM sqlite_sequence ORDER BY name;
```

```sql
PRAGMA integrity_check;     -- 预期一行 ok。检查 SQLite 内部结构。
PRAGMA foreign_key_check;   -- 应无行。

-- 应无行。每个对象应有对应帧，位置不得超出该卷已发布长度。
SELECT o.id, f.pack, f.pos, f.len FROM objects o
LEFT JOIN frames f USING(id) LEFT JOIN packs p ON p.id=f.pack
WHERE f.id IS NULL OR p.id IS NULL OR f.pos<0 OR f.len<0 OR f.pos+70+f.len>p.bytes;

-- 应无行。差分须指向先创建的 DATA，独立帧没有父键。
SELECT o.id, f.codec, hex(f.base), parent.id AS parent_id
FROM objects o JOIN frames f USING(id) LEFT JOIN objects parent ON parent.key=f.base
WHERE (f.codec IN (8,11,12) AND (o.kind<>0 OR parent.id IS NULL
                              OR parent.id>=o.id OR parent.kind<>0))
   OR (f.codec NOT IN (8,11,12) AND f.base IS NOT NULL);

-- 跟踪最新写入的整区差分。从 depth=0 的帧到独立基帧。没有这种帧时返回空集。
WITH RECURSIVE chain(id,depth) AS (
  SELECT max(id),0 FROM frames WHERE codec IN (11,12)
  UNION ALL
  SELECT p.id,c.depth+1 FROM chain c JOIN frames f ON f.id=c.id
  JOIN objects p ON p.key=f.base WHERE c.depth<13
)
SELECT c.depth,f.id,f.codec,f.pack,f.pos,f.len FROM chain c JOIN frames f ON f.id=c.id
ORDER BY c.depth;
```

SQL 查的是索引。要核对物理卷头、解码结果、清单子边和实际引用计数，运行 `anvil-vault verify REPO`。`verify` 先检查 SQLite 完整性与外键，再逐对象统计清单及差分边，最后加上所有快照根并与 `objects.refs` 比对。全量校验可以并行解码。删除前的 `audit(None)` 着重核对图与帧记录，并不承担整个库的载荷解码。`backup --strict` 则针对将发布的快照。[校验与严格模式](../src/maintenance.rs)

### 5.2 恢复演练

下面示例使用当前目录中已存在、停止写入的 `world` 测试数据。选择全新的 `review-vault`、`restored-1` 和 `restored-2` 路径。先备份，再改测试世界中的一个文件并做第二版。可保留第一版源文件的哈希以复核两份输出。

```text
anvil-vault init review-vault
anvil-vault backup review-vault world --strict --type manual --note first
anvil-vault restore review-vault 1 restored-1
```

修改测试世界后继续执行。`restore --durable` 会同步输出后发布到目标路径。

```text
anvil-vault backup review-vault world --strict --type manual --note second
anvil-vault snapshot-info review-vault 2
anvil-vault verify review-vault
anvil-vault delete review-vault 1
anvil-vault rebuild-index review-vault
anvil-vault list review-vault
anvil-vault restore review-vault 2 restored-2 --durable
anvil-vault verify review-vault
```

此时应只列出 2，`restored-2` 中各普通文件的相对路径和字节应与第二版源数据一致。测试索引丢失时，先复制静止仓库，在**副本**中将 `vault.db` 改名留存，再执行 `rebuild-index`、`verify` 和恢复。审查真实损坏事件前先保留原卷和两个目录文件。

### 5.3 按问题选回归测试

在仓库根执行 `cargo test --locked 测试名`，例如 `cargo test --locked region_chains_roll_over_and_survive_gc`。

| 要核对的现象 | 阅读入口 | 测试名 |
|---|---|---|
| 槽换扇区且时间变化，填充和尾巴仍完整 | [`LinearLayout`](../src/region/preprocess/linear.rs)、[`pack` / `unpack`](../src/region/preprocess.rs) | `relocated_slot_keeps_original_layout_and_chooses_required_wire_version` |
| 多线程生成的 AMCP 与单线程输出相同，提前失败不会卡死 | [`visit_records`](../src/region/mod.rs) | `parallel_recipes_preserve_wire_order_and_stop_on_error` |
| 普通块内 zlib 记录与原扇区残留字节可往返 | [普通块编码器](../src/codec.rs) | `codecs_and_sector_residue` |
| 超长区域链会另起基帧，删除较早快照后剩余快照可恢复 | [`DecodeJob`](../src/store.rs)、[对象回收](../src/maintenance.rs) | `region_chains_roll_over_and_survive_gc` |
| 引用计数偏低时删除不能破坏共享数据 | [`audit`、`delete_request`](../src/maintenance.rs) | `deletion_rolls_back_low_shared_count` |
| 载荷封签相符而解码结果与键不符，严格备份拒绝发布 | [`strict_root`](../src/maintenance.rs) | `strict_checks_decoded_bytes_even_when_the_frame_seal_matches` |
| 在发布边界强制退出，删除记录和回执恢复到同代 | [分卷故障注入测试](../src/volume.rs) | `deleted_snapshot_and_receipt_follow_publication_through_rebuild` |
| 主目录损坏时镜像需要独立确认，纯原生目录可重建导入快照及编号高水位 | [索引重建](../src/volume.rs) | `corrupted_catalog_requires_independent_confirmation`、`missing_index_preserves_native_metadata_and_deleted_id_high_water` |
| 备份或回滚的保护快照发布后中断，服务恢复有据可查 | [服务故障注入测试](../src/daemon/tests.rs) | `recover_at_publication_boundaries` |

本轮在 Windows 对基线 `a148a76` 和整理后的 CLI 各写入同一组两版数据。样本含迁移的 zlib 槽、非零尾部、异常 `.mca` 及普通数据，两边都产生了整区独立帧 9 和差分帧 11。10 个对象的内容键、引用数、帧参数、封签和位置相同，整卷文件哈希相同。两版程序交叉 `verify`，各恢复对方仓库的一个快照，并按相对路径及逐文件 SHA-256 对照原版世界。该实验检查写法整理的等价性。容量与耗时需在对应世界和目标磁盘上测量。
