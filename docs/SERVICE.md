# 常驻服务与 Java 主动协议（AVP2）

使用 MCDReforged 管理游戏时，可安装 [MCDR 前端插件](MCDR.md)，通过聊天或控制台操作此协议。

同一组世界由一个 Java 管理器协调。Rust 不发暂停、写入或重载指令；Java 不拿文件锁。管理器必须控制所有写世界的线程、模组和子进程；无法确保它们在窗口内不写时，请停服备份。回滚由独立于游戏 JVM 的启动器执行，关闭自动重启策略，不要在即将退出的插件中等待回滚。

## 启停与通信

```text
anvil-vault init REPO
anvil-vault start REPO WORLD
anvil-vault ctl REPO world-info
anvil-vault ctl REPO health
```

多世界部署可重复传入 `--world`。同样的参数也适用于离线 `backup` 和前台 `serve`。

```text
anvil-vault start REPO server/world --world server/world_nether --world server/world_the_end
anvil-vault ctl REPO world-roots INSTANCE
```

`world-roots` 的 AVP2 操作为 `roots`、状态为 `info`，结果是 JSON 路径数组，主世界在首位。实例持久保存整组路径，`ensure-running` 恢复同一绑定。各根目录以末级名称区分，忽略大小写判重。多世界快照的根目录直接包含各世界的子目录，普通 `restore` 会导出这一层。单世界快照的根仍然是世界内容。一次创建发布一个快照号，文件追踪和 MCA 路径提示按世界隔离。

多世界回滚先核对目标根目录的成员，再严格备份整组。暂存模式先生成所有暂存目录，记录切换意图，随后逐个改名。就地模式在第一次修改前记录整组意图。多个目录之间的文件系统切换并非原子操作。中断后保持 JVM 停止，逐一核对所有世界，再解除栅栏。暂存模式主世界的旧目录和暂存目录后缀为 `实例-请求号`，其他世界在各自父目录下再追加 `.world-1`、`.world-2` 等，顺序见 `world-roots`。

回滚成功后，后端在发出完成回执前用目标清单重建 MCA 差分提示。例如从 #3 回滚至 #2，#4 保存回滚前内容，#5 从 #2 对应路径的对象选择差分。相同内容仍可直接去重，首次出现的路径或已达到差分链上限的对象可写成完整帧。人工解除未完成的切换时会清空提示，下一次备份从人工确认的世界状态开始。

`start` 等待就绪才返回 PID；诊断在 `REPO/service.log`。由系统服务管理时直接运行前台 `serve [REPO] WORLD`。`REPO` 省略时取当前工作目录下的 `anvil-vault-repo`。**回滚默认启用**；只做备份的部署请显式加 `--no-rollback`（旧脚本如果依靠省略开关来禁用，现在必须修改）。`--allow-rollback` 仍可显式传入，二者不能同时使用。世界、仓库必须是互不包含的本地目录，不得由其他服务管理同一世界。Java 和 `ctl` 通过本地 Unix Domain Socket `REPO/service.sock` 向常驻 Rust 服务发送命令。Java 示例使用 JDK 17 的 `SocketChannel`，启动和离线恢复使用本地 CLI。`service-v2.db` 持久保存任务、依赖和释放状态。

命令行和常驻服务都把运行日志追加到仓库根目录的 `service.log`，重启后接着写。按 `request=` 可以串起一次服务任务的开始、告警和结果。完成记录带耗时，失败记录带原因，回滚会记下目标快照和保护备份编号。正常的状态轮询会略过。日志目前不自动轮转。

进程内通知在任务入队或终态事务提交后唤醒服务和等待者。`world-wait`、`world-admin-wait` 和 `ctl wait` 每次醒来都重读请求记录，超时返回当时的状态。空闲服务仍定期处理目录监听事件。设置 `ANVIL_STATS=1` 后，每次在线备份会向服务标准错误输出一行 `online_stats request=…`，分别列出捕获、等待 MCA、精确配方、外层压缩、评分、提交耗时（微秒）以及提前调度次数。配方和压缩是线程累计时间，可能超过单次备份的实际用时。

在 PowerShell 中可以实时查看末尾的记录。

```powershell
Get-Content .\anvil-vault-repo\service.log -Encoding UTF8 -Tail 30 -Wait
```


### 套接字协议

使用文件系统路径的 `AF_UNIX/SOCK_STREAM`。一个连接发送一个请求，读取一个响应后关闭。两种帧均由 4 字节大端无符号长度和等长正文组成。请求正文是按顺序排列的 UTF-8 参数，参数间用一个零字节分隔，末尾没有额外分隔符。请求 1 至 65536 字节，最多 32 项。例如 `world-info` 的请求头为 `00 00 00 0A`，后接这十个 ASCII 字节。响应长度包含一个状态字节，最大 4 MiB。`00` 后接下文定义的 UTF-8 AVP2 或 AV1 文本，`01` 后接 UTF-8 错误说明。读取时须按长度读满，提前 EOF 表示响应不完整。

每次等待上限 30000 毫秒，长任务可重复查询。服务允许最多 32 个连接同时处理，备份和回滚依旧按持久队列串行执行。连接中断时沿用原请求号和参数重试。服务离线期间，新请求须等重新连接后提交。`ctl health/jobs/status/wait` 在独占服务锁后可离线读取已保存的状态，`ctl resolve-rollback` 仅在离线时执行。离线 `wait` 立即返回当前状态。

Linux 和 macOS 使用私有仓库目录，并将套接字权限设为 `0600`。Windows 须使用支持 AF_UNIX 的本地文件系统和系统版本，由仓库目录的 ACL 限制连接者。服务信任具备端点访问权限的进程。套接字路径受系统字节数限制，建议选短的仓库绝对路径。启动时在服务独占锁内检查并清理上次意外退出留下的套接字，遇到同名普通文件或符号链接则停止。外部归档可排除 `service.sock`。


先用 `world-info` 获取并在管理器配置中固定 32 位十六进制仓库实例号 `INSTANCE`。响应结果为当前尚未释放的请求号，无则为 `-`。一个管理器的 I/O 线程串行处理用户请求；不要阻塞游戏 tick 线程。业务请求使用全新 UUID，在准备世界之前由管理器记录。重试沿用原实例、原 ID、原操作和参数。

## 世界操作

| 操作 | Java 提交前 | Rust 返回 `done` 之前 | Java 核验成功之后 |
| --- | --- | --- | --- |
| 在线备份 | `save-off`，执行 `save-all flush` 并等到所有保存、异步写入真正结束 | 提交快照和请求回执，结果为正整数快照号 | 执行 `save-on`，然后释放任务 |
| 回滚 | 回滚预检通过后，对实际游戏 JVM 发 `stop`，确认该进程已正常退出 | 严格全读并提交当前世界的保护快照，再持久恢复目标和切换目录；结果为 `target=N protection=P` | 校验 N 是请求的目标、P 是新保护快照，再启动服务器并释放任务 |

回滚预检：在选择目标或请求确认前调用 `world-info INSTANCE rollback`，若经过人工确认或倒计时，停服前再查一次。该命令只向正在运行的守护进程查询，不建任务、不占用世界。禁用回滚、实例不符、服务正退出时返回错误。成功的 AVP2 回执为 `AVP2 / INSTANCE / - / rollback-check / info / 活动请求号或 -`；仅在实例匹配且活动请求为 `-` 时继续。错误、无法连接或不认识的回执均不得停服。普通 `world-info` 的格式不变。

预检不是锁，也不授权重启游戏。如果在最后的检查之后守护进程崩溃或改策略重启，提交仍可能失败；若游戏已经停止，保持停服并按恢复流程核实。后端在禁用时拒绝新的回滚任务入队，仍可按原 ID 查询/重取已有回执；执行排队中的任务时再核对本次启动策略。

以下是两次不同的调用时序；尖括号须替换。`world-submit` **只在上述准备完成后**发送。

```text
ctl REPO world-submit INSTANCE ID saved backup-strict
ctl REPO world-wait INSTANCE ID 30000
ctl REPO world-release INSTANCE ID

ctl REPO world-submit INSTANCE OTHER_ID stopped rollback 17
ctl REPO world-wait INSTANCE OTHER_ID 30000
ctl REPO world-release INSTANCE OTHER_ID
```

每条命令以 `anvil-vault` 启动。`world-submit` 还支持可选的 `--after ID`。备份模式包括 `backup`、`backup-strict`、`backup-full`、`backup-full-strict`；`backup-live` 和 `backup-live-strict` 是前两者的别名。`full` 强制重读，`strict` 校验新快照可达数据。在线备份跳过根目录的 `session.lock`；停服后的保护备份不复用追踪缓存，也不排除该文件。

响应是 UTF-8，严格六个 TAB 分隔字段：`AVP2 / INSTANCE / ID / 操作（例：rollback 17） / 状态 / 结果`。仅结果中的 `%`、TAB、CR、LF 转义为 `%25`、`%09`、`%0D`、`%0A`；拆分后只解码一次。`world-info` 的 ID 为 `-`、操作和状态为 `info`。管理器核对版本、实例、ID、操作、状态和结果；**退出码 0、已提交、排队、运行中、超时和断线都不是许可**。`failed`、`cancelled`、`skipped`、`uncertain` 均保持停写或停服。详见 [Java 17 适配器](../examples/java/VaultPeer.java)：`backup` / `rollback` 开始；`step(ms)` 重试丢失的提交或等回执，返回空表示未结束。

同一世界一次只接受一个未释放的世界请求。相同请求重发不会多建快照；不同请求号不能抢占。完成回调后 `world-release`，其响应丢失可以重发，不重复 `save-on` 或重复启动。已释放请求不会再次给予 `done`。管理器进程自身崩溃后，不要根据墙钟或一次旧 `done` 自动重放游戏回调：先确认旧管理器已退出、实际游戏进程及写入状态，按持久化的原 ID 查询，人工核实并接管；失败的终态也只在人工处置后释放。若准备失败且请求尚未发送，Rust 无从知道世界状态，须在 Java 侧处置。

## 快照元数据与 Java 接口

每个快照都有 `id`、`created`（Unix 秒）、`kind` 和 `note`。自动任务在 Java 中指定 `AUTOMATIC`，用户操作指定 `MANUAL`。回滚时 Rust 创建 `rollback-protection` 快照，并在备注记录目标快照号和请求号。新导入的 Prime 快照标为 `imported`，直接导入保留原时间（秒）和 `comment`。备注上限为 4096 个 UTF-8 字节，允许空字符串、中文、制表符和换行。超限会报错，原文不会被截短。

v3 将快照元数据、服务回执和快照根一起发布。详情、列表、恢复和全库 `verify` 都核对快照元数据的校验值。运维人员可停服后运行 `rebuild-index REPO` 从目录和分卷恢复索引，见 [v3 仓库说明](ARCHIVE.md)。

```java
// 首次部署可用 VaultPeer.initialize / startBackend / discoverInstance，随后保存实例号。
var peer = new VaultPeer(exe, repo, configuredInstance, world);
String job = java.util.UUID.randomUUID().toString(); // 提交前由管理器持久记录
peer.backup(job, "backup-strict", VaultPeer.BackupKind.MANUAL, "升级模组前");
VaultPeer.Completion saved;
do { saved = peer.step(1000); } while (saved == null); // 在管理器 I/O 线程运行
var snapshot = peer.getSnapshot(saved.snapshot());
var page = peer.listSnapshots(0, 50); // page.more() 为真时，传 page.nextCursor() 继续

var audit = peer.verifyDatabase(java.util.UUID.randomUUID().toString());
while (java.util.Set.of("queued", "running", "waiting").contains(audit.state())) {
    audit = peer.stepMaintenance(audit.id(), 1000);
}
if (!audit.state().equals("done")) throw new java.io.IOException(audit.result());
// 成功结果为 snapshots=N objects=M
```

| Java 操作 | 作用与任务关系 |
| --- | --- |
| `backup`、`rollback`、`step` | 协调保存、停服和恢复。需要依赖时，向 `backup` 或 `rollback` 的重载传入前置请求 ID。 |
| `listSnapshots`、`getSnapshot` | 立即读取已提交元数据。遇到独占作业返回 busy，可重试。同一页按 ID 递增，翻页期间新增或删除版本会影响后续页。 |
| `verifyDatabase`、`scrubPublishedPacks`、`restoreSnapshot`、`deleteSnapshot`、`compactRepository`、`rebuildIndex` | 返回持久任务状态和请求号。`restoreSnapshot` 导出到新目录，切换正在使用的世界请调用 `rollback`。 |
| `submitMaintenance`、`submitAfter`、`stepMaintenance` | 提交维护命令或带前置条件的任务，并按 ID 等待结果。支持 `delete-range`、`watch`、`stop` 等原有操作。管理器重启后可以用原请求号查询。 |
| `health`、`jobs`、`cancel` | 检查服务和回滚栅栏、列出最近 128 个请求、取消队列中的任务。终态和执行中的任务遵循原有取消规则。 |
| `activeWorldJob`、`inspectWorldJob`、`releaseHandledWorldJob`、`resolveRollback` | 用于管理器重启后的人工接管。只有运维确认实际世界状态后才释放任务或解除栅栏。 |

### 自行实现前端时的线协议

以下各行省略 `anvil-vault ctl REPO` 前缀。Java 适配器处理参数编码、响应拆分和转义。

```text
world-submit INSTANCE JOB saved BACKUP_MODE [automatic|manual NOTE_HEX] [--after JOB_ID]
world-list INSTANCE CURSOR LIMIT
world-page INSTANCE PAGE normal|all [sizes]
world-snapshot INSTANCE SNAPSHOT_ID [sizes]
world-backup-report INSTANCE JOB
world-admin-submit INSTANCE JOB OP [ARG ...] [--after JOB_ID]
world-admin-wait INSTANCE JOB MS
admin INSTANCE health | jobs | cancel JOB | resolve-rollback JOB
```

- `NOTE_HEX` 为原始 UTF-8 的十六进制，空备注可写 `-`。省略类型和备注即 `manual` 和空串。带元数据的世界回执在操作字段中回显 `模式 类型 小写十六进制备注`，默认手动空备注仍仅回显模式。原 ID 重发必须匹配规范化后的类型、备注和依赖。
- `world-page INSTANCE PAGE normal|all`：从第 1 页起，每页 10 条，按 `(created DESC, id DESC)` 排列。`normal` 隐藏回滚保护备份；`all` 包含它。回执 ID 是页码，操作为 `page`、状态为 `done`；解转义后首行是过滤后的总数，余下各行与相同选项的 `world-snapshot` 格式一致。越过末页只返回总数。单次请求内总数与记录一致，跨页调用不冻结历史。MCDR 默认回滚与列表共用第一条普通记录，仍按配置限制导入备份的回滚。`world-list` 的原有 ID 游标遍历语义不变。
- 后台维护操作 `scrub` / Java `scrubPublishedPacks(job)` 只巡检已发布物理帧，返回 `packs=N physical_frames=M`；与 `verify` 独立。
- `world-list` 从游标 `0` 开始，取 `id > CURSOR` 的 1 到 256 条。AVP2 回执的 ID 是请求游标，操作为 `list`，成功状态为 `done`。解开 AVP2 转义后，结果首行为下页游标，`-` 表示末页。随后每行四列，用 TAB 分隔 `id / created / kind / note_hex`，备注为空时保留末尾空列。空页只有 `-`。`world-snapshot` 使用同样的四列单行记录，回执 ID 是快照号，操作为 `snapshot`。不存在的 ID、非法参数和仓库忙均以非零退出码返回。
- `world-page` 与 `world-snapshot` 可追加 `sizes`，在原四列后追加文件数、逻辑字节数（十进制，以 TAB 分隔）。按快照清单里的路径计数，跨页共享或去重的文件块照实际还原长度累加。省略该参数时只读取原四列。
- `world-backup-report INSTANCE JOB` 的 AVP2 操作为 `backup-report`，状态为 `info`。成功匹配任务时结果为 `SNAPSHOT_ID FILE_COUNT LOGICAL_BYTES PACK_GROWTH_BYTES`（空格分隔）。服务仅保留最近一次可用统计，请核对任务号和快照号。统计未生成或已被替换时结果为 `-`。保存开关和释放请求应按原有 `world-wait` 完成回执处理。
- 维护操作 `verify-detail` 执行整库 `verify`。`running` 期间的结果可为空、`sqlite`、`plan`、`objects=已完成数/总数`、`snapshots` 或 `refs`，分别用于刚开始、SQLite 检查、准备读取顺序、对象校验、快照根和元数据、引用计数。对象阶段的计数在遍历期间约每五秒更新。`done` 返回 `snapshots=N objects=M packs=P pack_bytes=B`，其中 `B` 是全部已提交分卷字节数。原 `verify` 回执仍为 `snapshots=N objects=M`。
- `world-admin-submit` 和 `world-admin-wait` 返回 AVP2 六列，操作字段为规范化维护命令（如 `delete 17`）。`done` 表示维护成功，失败原因在结果字段。管理回执仅用于该维护任务。`admin INSTANCE ...` 先核对实例，再返回原有 AV1 控制响应。
- 离线 CLI 也支持 `backup REPO SOURCE --type manual --note "升级前"` 和 `snapshot-info REPO ID`。原有 `list REPO` 和队列 `list` 继续返回两列编号和时间。

## 其他任务

`ctl REPO submit ID OP [ARGS] [--after ID]` 提交维护任务；不能绕过 `world-submit` 发起世界任务。`list [cursor]` 返回最多 256 行，`verify` 校验，`compact` 整理，`rebuild-index` 独占重建索引，`restore SNAP` / `restore-durable SNAP` 恢复到世界同级的新目录 `.anvil-out-实例-请求号`。`delete SNAP` / `delete-range LO HI` 删除版本，`watch` 返回追踪统计；`stop` 排空已提交的作业并退出。直接执行 `ctl [REPO] stop` 会返回停机请求号，排空期间再次执行可查询同一请求，已离线则返回 `offline`。`ctl [REPO] ensure-running INSTANCE` 连接已绑定的服务或按保存的世界目录和回滚策略启动它，成功后返回 `world-info` 回执。`status ID`、`wait ID [ms]`、`jobs`、`cancel ID` 用于查询和取消；这些管理输出保持 `AV1`，不是 Java 写入许可。`health` 独立检查进程锁和回滚栅栏。

作业按提交顺序串行；`--after` 只能引用已存在、最终成功的前置任务，否则跳过。运行中的作业不可取消。已受理的任务可在服务重启后按回执恢复。已生成的保护快照是可独立列出、恢复和验证的正式版本，不是临时目录；它仍可被显式删除。不要在未核实恢复结果前执行覆盖保护版本的清理策略。

## 可选的就地回滚

默认 `rollback_mode=staged`。要减少回滚临时空间，把仓库 `vault.conf` 中的配置改为 `rollback_mode=in-place`，下次回滚即生效。停服后须保持世界目录由后端独占，包含嵌套挂载点或绑定挂载的世界请使用默认模式。

就地回滚会在严格保护快照发布后对比两版清单，保留内容相同的文件，在原目录删除目标版多余的条目，并用同目录临时文件逐个恢复变化的文件。完整世界刷盘后才允许重启。此模式只保留仓库里的保护快照。进程在首次改动后中断时，世界可能混有两个版本的数据。保持服务器停止，通过 `status` 找到保护快照编号，使用 `restore` 恢复选定快照到空目录，人工核验并放回世界路径，再用 `resolve-rollback` 解锁。

## 故障与格式边界

- 保护快照与其专属请求回执在同一仓库事务提交；保护失败不触碰原目录。保护到切换全程共用仓库独占锁。保护提交后、切换意图之前中断，服务重启按原请求复用并验证保护快照；如存在冲突的暂存目录则报错，不覆盖它。
- 切换先写持久意图，再把原世界改名为 `.anvil-old-实例-请求号`，将已校验的 `.anvil-stage-实例-请求号` 替换到原位置。两次改名均同步父目录。清除意图与写 `done` 在同一个任务事务；旧目录是附加保障，不能代替保护快照。
- 意图存在而结果不确定时，保持停服。保全仓库和各目录，用 `health` 查看 `rollback_fence`。人工核验或从保护快照恢复，在服务停止时把选定的目录放回世界路径，再执行 `ctl REPO resolve-rollback ID`。该命令只解除栅栏，保留 `uncertain`，**不授权自动启动**。不要删除 SQLite 日志或伪造完成。
- `start`、`serve`、`ctl` 遇到 `service-v1.db` 或 `rollback.pending` 直接拒绝，不读取旧队列，也不接管或迁移保存/回滚授权。不要靠删除标记绕过未决回滚。保留原现场，在独立的新 v3 仓库与新实例上建立会话。`service-v2.db` 是当前 AVP2 队列，并非 v2 仓库索引；已有队列缺表时会报错，不会补表或发新实例号。

## 增量读取边界

Windows 使用子树通知报告活动。每次备份仍枚举文件名以发现新增、删除、移动及空目录；通知、大小和 mtime **都不是**跳过内容的依据。对本机固定 NTFS 卷，在暂停窗口查询卷的 USN 日志身份/有效范围，核对文件身份、每文件 USN、大小、变更时间与上一已提交快照的缓存。在成功取得短期排他读句柄的文件上才建立或使用该记录。句柄只活到本次读取结束，不跨备份保留，不干扰 Java 恢复后的替换或重命名。

Windows 遇到其他数据句柄、可写映射、无权限或无法核对日志时，回退到读取该文件；若文件也不可读则任务失败。卷、日志或基线更换时丢弃缓存。Windows 的 `backup-strict` 可以少读源文件，但仍验证仓库中可达的复用内容。

### Linux 和 macOS：选择如何读源文件

在 `REPO/vault.conf` 设置 `unix_tracking`。未设置时等同 `full`。该设置只影响这两个平台的常驻在线备份，不改变快照格式、Windows USN、离线 CLI 或停服后的回滚保护备份。配置在下一次在线备份读取；模式切换后第一次全读。

| 设置 | 适用条件与行为 |
| --- | --- |
| `unix_tracking=full` | 默认。每次读取所有源文件内容；无法控制全部写入方或不确定文件系统行为时选此项。全读也需要一致的保存窗口。 |
| `unix_tracking=mtime` | 枚举目录，打开普通文件，核对设备号、inode、长度、mtime 和 ctime（含系统报告的纳秒部分）。只有与上次已提交快照的同路径记录一致才复用。无需目录监听。ctime 是状态变更时间，不是创建时间。 |
| `unix_tracking=watch` | 先注册递归监听：Linux 用 inotify，macOS 用 FSEvents。文件或目录事件使对应路径及缓存中的子树失效；其余候选仍须通过与 `mtime` 相同的核对。没有事件绝不单独构成复用依据。 |

三种模式都枚举名称，能记录删除、重命名和空目录。缓存只存在于守护进程内，最多 16,384 个文件；多硬链接文件、其他设备上的文件、无法取得指纹和超出缓存的文件都读取内容。重启、切换世界目录、仓库基线变化或显式 `backup-full` 后重新全读。Unix 的 `backup-strict`、`backup-full-strict` 也不复用源内容，并校验仓库中的可达对象。`ctl REPO submit ID watch` 后用 `wait ID` 查询 `tracking`、`notifications`、`last_read_bytes`、`last_reused_bytes`；这些计数是逻辑源内容字节，不是磁盘流量或压缩率。

**故障处理。** 监听无法建立时用全读，不暗中改用 `mtime`。收到溢出、要求重扫、根目录变化或无法定位的通知，或者待处理路径超限时，丢弃该监听及缓存。下次备份重新注册、全读建基线。若提交前已收到的事件否定了本次实际复用的条目，拒绝发布；保持 Java 停写，核实写入方后按协议重试全读。过期或合并事件可能造成额外重读，但不能用于授权写入。

**不能保证的情况。** 相同长度和时间戳不是字节相等的证明；时间精度不足、inode 重用、网络或虚拟文件系统的属性缓存都可能造成误判。inotify 不能可靠报告 mmap 写入或其他主机产生的远程变更，递归注册新目录也有窗口；FSEvents 会延迟、合并或丢失事件。即使内容变化后 mtime 被恢复，ctime 或事件通常能发现，也不保证一定发现。不要用文件创建时间、Linux `F_SETLEASE`、监听静默或 Btrfs 快照作为此功能的正确性前提。本实现不获取租约、不创建文件系统快照、不注入 JVM。启用快速模式前应确认 Java 已等待所有写入结束；对于长期可写映射、未知写入方或网络卷，停服后全读。定期使用 `backup-full-strict` 重新建立基线；它不能追溯修正已提交的旧版本。

这个机制优化**源文件读取量**，不改变压缩格式，不代表仓库变小，也不是对不合作写入者的原子快照。协议适配器不是某一版本的 Paper/Fabric 插件：实际接入时必须覆盖该服务端和模组的所有世界写入路径。

## 备份并行度和 MCA 缓存

在仓库的 `vault.conf` 设置下列参数。服务每次接受备份时重新读取配置。

```ini
workers=auto
memory_mib=4096
mca_cache_mib=512
```

- 新仓库默认使用 `workers=auto`。服务和离线 `backup` 根据进程可用的逻辑核数、内存预算和本批待编码的区域数并行处理 MCA。一个批次中的区域少时，剩余的编码线程可用于同一区域的区块。整区编码沿用按世界逻辑大小选择的格式策略，仅调高内存预算不会强制小世界切换编码格式。配置文件中显式指定 `workers=4` 会限制并发，改为 `auto` 即可解除这个限制。
- `mca_min_world_mib` 按本次快照的总逻辑大小决定何时启用整区编码，默认 32 MiB，达到门槛即启用。可在 `vault.conf` 显式设置其他门槛。这会改变之后备份的编码选择，已有快照仍按各自的格式读取。取值为非负整数，设为 0 时仍受小于 6 MiB 的原样存储策略约束。单个 MCA 仍需在 8 KiB 到 16 MiB 之间并通过布局检查。服务、离线备份及 PB 直接导入均读取此项。[两个真实快照序列的体积、耗时和工作集对照](benchmarks/mca-threshold-20261202.md)
- `memory_mib` 是备份缓冲区与并行度的规划值，显式设置时至少 256 MiB。省略时按世界逻辑字节数的两倍规划基础预算，最高 4 GiB。空仓库首备遇到多个可整区编码的 MCA 时，再按候选文件数、可用逻辑核、压缩等级和系统可用内存调整。首版按最多 6 个整区编码线程补足预算，大世界仍可用原基础预算调度更多线程。[首版预算实测](benchmarks/first-backup-memory-20261202.md)。编码器最多使用 4 GiB 的自动预算，按采样时可用内存预留至少四分之一或 1 GiB（取较大者），低内存时至少保留一个工作线程。Linux 在可读取时还计入当前进程的 cgroup 内存余量。读取内存信息失败时沿用基础预算。显式设置 `memory_mib` 优先。进程工作集还包含 SQLite、线程栈、分配器等开销。离线命令可用 `backup REPO SOURCE --memory-mib 4096` 临时覆盖。整库校验另使用 `verify REPO --memory-mib N`。
- 服务在内存中保留近期编码过的整区 MCA 原文，用于下一次同一区域的差分编码。默认上限为基础预算的四分之一，并为编码预留至少 256 MiB；`mca_cache_mib=0` 关闭缓存。首备新增预算用于编码线程，缓存仍按基础预算规划，内存紧张时可进一步缩减。缓存按需增长，达到上限时淘汰较早写入的区域。离线 `backup` 每次独立启动，仅使用本次编码的并行能力。
- 复用父区域前，逐层读出库中的帧并验证封签，与缓存记录的整条链核对。未命中时从仓库解码父区域。源文件读取仍取决于所选追踪模式，回滚前的保护备份始终全读并在事务中严格验证。
- 回滚有两段解码开销。保护备份在同一事务内并行校验相互独立的 MCA，差分族仍按父子顺序校验。随后从目标快照并行还原 MCA，在临时目录逐个写文件，完整同步后才切换。`workers` 和 `memory_mib` 也限制恢复的并发：目标恢复未指定内存时按 2 GiB 规划，预留 96 MiB，每个区域解码槽按 192 MiB 估算，最多 16 槽，不超过可用核数或显式线程数。不是进程内存硬上限。仅恢复时若无法读取或解析配置，会保守地用单线程；不会因此放宽保护备份的要求。[分段实测与计时口径](benchmarks/rollback-20261201.md)
- `watch` 的 `mca_cache_bytes` 是当前缓存的原文容量，`mca_cache_hits` 是本轮缓存复用父区域的次数。备份失败、服务重启和执行校验、恢复、删除、整理、回滚时清空缓存，命中计数从零开始。以上参数可在 Java 现有提交和等待协议下使用。

守护进程在 `saved` 后遇到异步写入时会重新捕获变动的文件。默认重试上限、提交前复核、独立文件清单和失败接管见 [MCDR 在线读取规则](MCDR.md#save-all-flush-回执后的写入)。

## 发布回执和维护告警

备份和删除的 `done` 仍返回纯数字（快照号或删除数量）。如果发布流程报错，服务在原仓库锁内比较索引和 `CURRENT.avc`，按 `实例:请求号` 查找回执，确认目录落盘后才返回 `done`。两者一致且无回执是 `failed`；无法证明一致或持久化是 `uncertain`。`failed`、`uncertain`、普通 `health` 和维护告警都不是恢复写入或重启的许可。回滚的停服、严格保护备份、切换意图和人工消除栅栏的要求不变。

`ctl REPO world-warning INSTANCE ID` 返回 AVP2 的 `warning / info` 记录，结果为空表示没有记录到告警。维护告警与成功作业状态在同一队列事务中写入。原版玩家统计晚写的告警在仓库发布前写入服务队列，发布成功后可凭同一个请求号取回。它们记录请求当时的状态。MCDR 在 `save-on` 和释放成功后显示它；Java 使用 `jobWarning(id)`。使用原请求号重查，不要因镜像更新失败重做备份或删除。服务重启会核对运行中、结果未确定及标记失败的备份/删除，以当前 v3 的已发布回执为准；不会重放已跳过的依赖，不会替 Java 执行游戏回调。

确认报错原因后，`anvil-vault repair-mirror REPO` 或后台作业 `repair-mirror` 只重写元数据镜像；无法确认 `CURRENT` 与索引一致时会拒绝。若报索引与目录不符，保留原仓库副本，排除介质问题，独占执行 `rebuild-index`，再重启服务查询同一请求。清理未完成的卷使用 `compact`，不要手删分卷。两次发布之间的断电仍应按恢复规程处理。

`watch` 的 `last_read_bytes` 保留旧语义（缓存未命中文件的逻辑大小，重试可能重复计数）。新增计数针对最近一次进入在线备份路径的请求，含已执行但最终失败的读写：`capture_bytes` 是捕获时的源读取；`compare_bytes` 是与捕获副本比较时的源读取；`final_read_bytes` 是发布前复哈希的源读取。`capture_retries` 是额外尝试次数，`retried_source_bytes` 是已被下一次尝试取代的源读取，**已包含在前两项内，不可再加**。`spool_write_bytes`、`spool_read_bytes` 是临时文件的实际写入、读取。均不包含数据库、分卷、OS 页缓存和设备层统计；物理 I/O 应在同一时段从系统另行采集。
