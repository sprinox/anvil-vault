# 常驻服务与 Java 主动协议（AVP2）

一个世界由一个 Java 管理器协调。Rust 不发暂停、写入或重载指令；Java 不拿文件锁。管理器必须控制所有写世界的线程、模组和子进程；无法确保它们在窗口内不写时，请停服备份。回滚由独立于游戏 JVM 的启动器执行，关闭自动重启策略，不要在即将退出的插件中等待回滚。

## 启停与通信

```text
anvil-vault init REPO
anvil-vault start REPO WORLD --allow-rollback
anvil-vault ctl REPO world-info
anvil-vault ctl REPO health
```

`start` 等待就绪才返回 PID；诊断在 `REPO/service.log`。由系统服务管理时直接运行前台 `serve REPO WORLD [--allow-rollback]`。回滚默认禁用。世界、仓库必须是互不包含的本地目录，不得由其他服务管理同一世界。Java 用 `ProcessBuilder` 参数数组调用 `ctl`，从 stdout 读一行，stderr 只用于诊断。没有 socket、JNI 或 FastIPC。Java 不直接打开数据库；Rust 通过 `service-v2.db` 维护持久任务队列。仓库目录的 OS 权限是信任边界：能写仓库或替管理器提交请求的进程必须可信。

先用 `world-info` 获取并在管理器配置中固定 32 位十六进制仓库实例号 `INSTANCE`。响应结果为当前尚未释放的请求号，无则为 `-`。一个管理器的 I/O 线程串行处理用户请求；不要阻塞游戏 tick 线程。业务请求使用全新 UUID，在准备世界之前由管理器记录。重试沿用原实例、原 ID、原操作和参数。

## 世界操作

| 操作 | Java 提交前 | Rust 返回 `done` 之前 | Java 核验成功之后 |
| --- | --- | --- | --- |
| 在线备份 | `save-off`，执行 `save-all flush` 并等到所有保存、异步写入真正结束 | 提交快照和请求回执，结果为正整数快照号 | 执行 `save-on`，然后释放任务 |
| 回滚 | 对实际游戏 JVM 发 `stop`，确认该进程已正常退出 | 严格全读并提交当前世界的保护快照，再持久恢复目标和切换目录；结果为 `target=N protection=P` | 校验 N 是请求的目标、P 是新保护快照，再启动服务器并释放任务 |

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

## 其他任务

`ctl REPO submit ID OP [ARGS] [--after ID]` 提交维护任务；不能绕过 `world-submit` 发起世界任务。`list [cursor]` 返回最多 256 行，`verify` 校验，`compact` 整理，`restore SNAP` / `restore-durable SNAP` 恢复到世界同级的新目录 `.anvil-out-实例-请求号`。`delete SNAP` / `delete-range LO HI` 删除版本，`watch` 返回追踪统计；`stop` 排空已提交的作业并退出。`status ID`、`wait ID [ms]`、`jobs`、`cancel ID` 用于查询和取消；这些管理输出保持 `AV1`，不是 Java 写入许可。`health` 独立检查进程锁和回滚栅栏。

作业按提交顺序串行；`--after` 只能引用已存在、最终成功的前置任务，否则跳过。运行中的作业不可取消。服务离线时队列可能仍能接受请求，但不会执行它。已生成的保护快照是可独立列出、恢复和验证的正式版本，不是临时目录；它仍可被显式删除。不要在未核实恢复结果前执行覆盖保护版本的清理策略。

## 故障与升级

- 保护快照与其专属请求回执在同一仓库事务提交；保护失败不触碰原目录。保护到切换全程共用仓库独占锁。保护提交后、切换意图之前中断，服务重启按原请求复用并验证保护快照；如存在冲突的暂存目录则报错，不覆盖它。
- 切换先写持久意图，再把原世界改名为 `.anvil-old-实例-请求号`，将已校验的 `.anvil-stage-实例-请求号` 替换到原位置。两次改名均同步父目录。清除意图与写 `done` 在同一个任务事务；旧目录是附加保障，不能代替保护快照。
- 意图存在而结果不确定时，保持停服。保全仓库和各目录，用 `health` 查看 `rollback_fence`。人工核验或从保护快照恢复，在服务停止时把选定的目录放回世界路径，再执行 `ctl REPO resolve-rollback ID`。该命令只解除栅栏，保留 `uncertain`，**不授权自动启动**。不要删除 SQLite 日志或伪造完成。
- 升级 AVP1 前，用旧程序排空任务、处理切换意图、停服并退出现有 Java 会话和旧守护进程。v2 遇到活跃旧请求或会话会拒绝启动，不迁移旧授权；保留 `service-v1.db` 供审计。配置新的 `world-info` 实例号。不要混用两个版本的管理工具。

## 增量读取边界

Windows 使用子树通知报告活动。每次备份仍枚举文件名以发现新增、删除、移动及空目录；通知、大小和 mtime **都不是**跳过内容的依据。对本机固定 NTFS 卷，在暂停窗口查询卷的 USN 日志身份/有效范围，核对文件身份、每文件 USN、大小、变更时间与上一已提交快照的缓存。在成功取得短期排他读句柄的文件上才建立或使用该记录。句柄只活到本次读取结束，不跨备份保留，不干扰 Java 恢复后的替换或重命名。

有其他数据句柄、可写映射、无权限、无可用日志或无法证明文件版本时，回退到读取该文件；若文件本身也不可读则任务失败。卷或日志更换、日志回绕跨过基线、进程重启、仓库基线变化或显式 `backup-full` 均丢弃旧基线；若备份中途才发现日志不连续且已复用内容，本次不发布。缓存最多 16,384 个文件；其余文件正常读取。非 Windows 目前不使用此快捷路径。`backup-strict` 可以少读源文件，但仍验证仓库中可达的复用内容。

这个机制优化**源文件读取量**，不改变压缩格式，不代表仓库变小，也不是对不合作写入者的原子快照。协议适配器不是某一版本的 Paper/Fabric 插件：实际接入时必须覆盖该服务端和模组的所有世界写入路径。
