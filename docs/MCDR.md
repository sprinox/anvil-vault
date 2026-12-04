# MCDR 前端与 Prime Backup 对齐说明

Anvil Vault 插件让玩家和控制台使用 `make`、`list`、`back` 管理同一个 Rust 仓库。插件跟随 MCDR 运行，停掉游戏 JVM 后仍能等待回滚回执。世界数据、历史导入和回滚前保护备份均由 Rust 处理。

## 安装与首次验证

1. 准备 MCDReforged ≥ 2.12.2、Python ≥ 3.9、与插件同一版本的 `anvil-vault`。插件只依赖 MCDR。Windows、Linux、macOS 均通过同平台的 `anvil-vault ctl` 访问本地 `service.sock`。Windows 的标准 Python 构建有的未导出 `socket.AF_UNIX`，这条路径也能工作。
2. 把 `.mcdr` 放入 MCDR 的 `plugins/`，把后端程序放入 `config/anvil_vault/`。支持发布页的原文件名，也支持 `anvil-vault.exe`（Windows）或 `anvil-vault`（Linux/macOS）。Unix 上请给文件加执行权限。
3. 重载插件或启动 MCDR。首次加载时插件会创建 `config.json`，在同一目录下创建 `anvil-vault-repo/`，启动后端并把实例号写回配置。世界尚未生成时，插件会在游戏启动完成后重试。执行 `!!vault status`，空闲时后端未释放世界请求显示 `-`。
4. 在世界副本上执行 `!!vault make 演练`，用 `!!vault list`、`!!vault show 1` 核对结果。

### 自定义路径和已有仓库

`repository` 和 `executable` 的相对路径都相对于插件的 `config.json`。两项也接受绝对路径。要指定新仓库，可以在首次加载前创建下面的配置。仓库和世界目录必须分开，请使用尚不存在的仓库目录名，父目录可以存在。

```json
{
  "repository": "../backups/survival",
  "executable": "bin/anvil-vault.exe"
}
```

插件首次绑定时，从 MCDR 的 `working_directory` 查找 `server.properties`，读取 `level-name`，缺省取 `world`。启动脚本另行指定世界或属性值含 Java 转义时，可在插件配置中用 `world` 指定实际要备份的目录。`world` 相对于游戏工作目录，也可填绝对路径。

Bukkit 等服务端使用多个独立目录时，在**首次绑定前**填写主世界和额外的目录。路径相对于同一个 `working_directory`，也支持绝对路径。

```json
{
  "world": "world",
  "extra_worlds": ["world_nether", "world_the_end"]
}
```

只填写独立世界。主世界下的 `DIM-1`、`DIM1` 本来就在备份范围内。各目录必须存在，末级名称须唯一，目录之间以及目录与仓库之间不能嵌套。插件每次 `make` 对全组执行一次保存握手，收到一个快照号。`back` 停服后对全组创建一份保护快照，再还原所选版本。请确保游戏和插件在这次保存握手中覆盖所有已配置世界。

服务实例绑定固定的一组目录。重载会核对已绑定的多世界配置。已有单世界实例要改成多世界时，请保留原仓库，在插件配置指定新的 `repository`、清空 `instance` 并填写整组目录。在原仓库执行 `restore` 仍可导出原有快照。

自动创建的仓库默认允许回滚。要禁用回滚，可先用 CLI 执行 `init REPO` 和 `start REPO WORLD --no-rollback`。接入已经绑定过服务的仓库，请保留原 `instance`，或核对世界后填入 `ctl REPO world-info` 输出的 32 位实例号。之后插件按原世界和回滚策略启动后端。已绑定的仓库缺失时会报错，请先检查路径及磁盘挂载。

MCDR 正常退出时会通知后端排空队列并退出。仅重启游戏或热重载插件时，后端继续运行。

请让 MCDR 直接管理前台游戏进程。支持列表启动参数的 MCDR 可使用 `start_command: [java, -jar, server.jar, nogui]`。使用包装脚本时，脚本必须等待实际 JVM 并传回它的退出码。禁用外部守护器的自动重启，以及其他插件、RCON 和定时脚本对同一世界的保存、停服、重启操作。MCDR 从非正常退出的包装器无法推断子进程是否仍在写世界。使用正确的 MCDR handler，确认它能区分玩家聊天和真正的服务端日志。

## 命令与权限

| 命令（省略前缀） | MCDR 等级 | 行为 |
| --- | ---: | --- |
| `help` | 0 | 显示用法 |
| `make [备注]` | 1 | 创建手动备份，是否逐版严格校验取决于 `verify_on_backup`，备注允许中文和空格，上限 4096 UTF-8 字节 |
| `list [页码] [--all]` | 1 | 每页 10 份，按时间从新到旧，同秒按 ID 降序。每行显示编号、逻辑大小、时间、类型和备注。游戏内悬停可看文件数、精确字节数和完整备注。点击翻页按钮会填入命令，按回车发送。上下页保留当前筛选，`--all` 包含回滚保护备份。控制台给出翻页命令 |
| `show <ID>` | 1 | 查看本机时间、类型、文件数、逻辑大小和完整备注，支持 `17` 或 `#17`。点击列表中的编号可填入详情命令。管理员另有回滚 `[>]` 和删除 `[x]` 按钮，发送命令后仍需确认 |
| `status` | 1 | 显示前端正在进行的操作、本地处置阶段与后端未释放世界请求号 |
| `back [ID]` | 2 | 无参数时选择最新的非 `rollback-protection` 快照。确认的是显示的固定 ID。显式 ID 可以恢复保护快照 |
| `delete <ID>` | 2 | 显示固定目标，确认后提交单快照删除 |
| `confirm` / `abort` | 2 | 只接受原发起者。可取消待确认操作和回滚倒计时。开始停服后继续由后端处理 |
| `database validate` | 4 | 校验全库。耗时较长时约每 30 秒报告排队状态或实际检查阶段，对象阶段显示已完成数和总数。成功列出耗时、快照数、对象数、分卷数和已提交分卷大小，失败显示后端原因 |

同一时刻只接受一项修改操作，包括等待确认、停服、维护和释放。重复点击给出忙提示。最多并发四项只读查询。后端在独占任务期间也可能返回 busy。列表和详情按快照清单统计已收录的文件数和逻辑大小，同内容的不同路径各算一个文件，导入的历史也可查询。`back` 仅取目标快照的元数据。并发的外部增删会影响翻页，部署时应只有一个世界管理器。

## 保存、回滚和定时备份

在线 `make` 等待 `save-off` 的成功日志，接着执行 `save-all flush`。它收到服务端保存完成日志后，等待 `post_save_delay_ms` 毫秒，再向 Rust 提交 `saved backup`。等待期间保持 `save-off`。成功回执必须匹配实例、请求 UUID、操作和正整数快照号，之后才执行 `save-on`。最后等待开启自动保存的成功日志，释放世界请求。玩家聊天、控制台输入和部分匹配均不能触发确认。服务端确认后仍有异步写入时，Rust 按下述规则处理。

手动和自动备份完成后，插件广播快照编号、类型、备注、耗时、文件数和体积。**逻辑大小**是将这一版完整还原后的文件字节总和。**分卷新增**是本次写入后仓库已提交分卷字节数的净增量，包括清单帧。索引、日志和文件系统分配空间另计。在线备份还区分保存准备（含配置的保存后延迟）与从提交到收到完成回执的时间。插件在恢复自动保存并释放世界请求之后查询本次统计。缺少统计时仍报告备份成功。告警详情带快照号写入 MCDR 日志。玩家执行 `make` 时，插件还会将详情单独回复给发起玩家。定时任务、控制台任务以及玩家离线后的告警可在日志中查看。

日常手动和自动备份默认 `verify_on_backup: false`。后端仍核对源文件并将分卷、目录与成功回执持久化，节省的是发布前逐个解码新快照可达对象的时间。已有分卷的潜在损坏可能到恢复或校验时才发现。要在每次备份中检查这些对象，在插件 `config.json` 中设置 `"verify_on_backup": true` 并重载插件。需要单独检查整库时执行 `!!vault database validate`，校验期间游戏可正常自动保存。停服回滚前的保护备份始终严格校验。

回滚确认后，原本在线的服务器由 MCDR 软停。插件等待对应的 `on_server_stop`、退出码 0、PID 消失并核对进程代次。Rust 严格全读生成保护快照，再切换到目标。前端只在回执中的目标等于指定 ID 且保护 ID 大于目标时启动游戏。停服期间执行手动备份或回滚，要求本次加载的插件已观察到正常退出，并保持原有停服状态。加载插件前就已停掉的服务器可用离线 CLI 处理。保护快照只由 Rust 创建一次。

| 配置 | 默认 | 说明 |
| --- | --- | --- |
| `allow_imported_rollback` | false | PB 导入记录默认不允许通过聊天回滚。先把目标导出到临时目录，确认顶层和当前世界完全一致，再设为 true。不会自动剥掉一层 `world/` |
| `save_off_regex` / `save_on_regex` | `Automatic saving is now disabled` / `enabled`，以及 `Saving is already turned off` / `on`，允许 `System chat: ` 前缀 | 修改语言、服务端或代理后，用该服真实输出配置完整正则列表 |
| `saved_regex` | `Saved the game`、`Saved the world`、`System chat: Saved the game` | 每个表达式都对 handler 解析后的完整消息执行 `fullmatch` |
| `post_save_delay_ms` | 0 | 在线手动和定时备份在保存回执后的等待毫秒数。设为 `1500` 即等待 1.5 秒，`0` 表示立即提交 |
| `save_timeout_seconds` / `stop_timeout_seconds` | 600 / 180 | 每个保存确认步骤和正常停服的最长等待秒数 |
| `confirm_seconds` / `countdown_seconds` | 60 / 10 | 确认有效期和回滚停服前倒计时 |
| `interval_minutes` | 0 | 大于零启用在线定时备份，类型为 `automatic`。备份成功后重新计算间隔。到点时上一项写任务仍在执行、有待处置回执或游戏已停服，就跳过本轮，等下一个周期。 |

空服启动或最后一名玩家离开后，下一个周期会备份一次。成功后，持续空服的周期全部跳过。玩家重新加入后恢复定时备份。如果最后一人在备份途中退出，下一个周期仍会保存离开后的世界。手动 `make` 随时可用，空服时成功的手动备份也算这一版。旧配置中的 `require_player_activity` 已停用，上述规则自动生效。

在游戏运行中加载插件时，历史在线人数未知。插件在定时备份时执行 `list`，识别原版英文的空服回执后开始跟踪后续加入和离开。自定义服务端回执无法识别时，继续按周期备份，直到插件观察到游戏重新启动。

## 故障和人工接管

`config/anvil_vault/pending.json` 在第一次改变游戏状态之前记录原实例、仓库、UUID、操作和阶段。IPC 报错按原 ID 原参数有限重试。超时、错误回执、插件重载或后端重启后遇到不确定状态，前端保留记录并阻止新修改。它不会根据旧的 `done` 自动恢复游戏。重启 MCDR 时须避免其默认自动启动游戏，必要时用 `mcdreforged start --no-server-start`。

1. 暂停定时器和其他写入方，确认旧管理器已退出。保留 `pending.json`，检查 `!!vault status`、MCDR 日志与 `anvil-vault ctl REPO world-info`，核对实例、实际 JVM 和世界路径。
2. 记录中的 `prepare` 表示可能已经 `save-off` 或停服但尚未提交。`submit` 表示请求可能被接收，可用 `ctl REPO world-wait INSTANCE UUID 0` 检查。维护操作用 `world-admin-wait`。若不存在该 ID，须同时检查 `world-info` 和后端在线状态，不能只凭一次连接错误判断没有请求。
3. 对已提交的世界任务，等到终态并核对整条回执和快照。`callback` 表示 `save-on` 或启动可能已经执行。`release` 表示游戏回调已经返回。管理员应根据实际进程和保存状态决定是否需要补做回调。处理完成后，使用**同一个** ID 执行 `ctl REPO world-release INSTANCE UUID`，确认 `released`。维护任务无需 `world-release`。未提交的准备失败须由管理员在检查游戏后决定是否重新开启自动保存。
4. 确认服务没有遗留世界任务、实际状态安全后，把该次 `pending.json` **移出插件数据目录留档**。遇到 `rollback_fence` 或 `uncertain` 请先按 [AVP2 恢复说明](SERVICE.md) 检查保留目录。仅移动本地记录不会解除 Rust 的回滚保护。

## `save-all flush` 回执后的写入

在线备份在保存回执和配置的延迟之后逐个捕获文件。延迟给异步保存留出时间。模组仍可能写入，快照中的文件可能来自不同时间。备份完成后 MCDR 恢复自动保存并广播快照号。服务日志记录每项告警，`world-warning` 返回总数及最多八个示例。

| 源目录情况 | 快照中可以恢复的内容 |
| --- | --- |
| `level.dat_old` 等普通文件捕获后又被修改、替换、删除或无法复核 | 保留已捕获的字节，并报告路径 |
| 文件在成功捕获前消失、变成特殊文件或无法读取 | 跳过该项并告警。恢复时该路径缺失 |
| 文件读取期间不断变化 | 最多尝试三次。三次均无法得到稳定内容时，跳过该文件并告警 |
| 扫描后目录成员变化 | 保留已捕获的成员并告警。扫描之后新增的成员留到下次备份 |
| 玩家统计或声明为独立的文件在捕获后继续写入 | 捕获时复读确认字节和 EOF，发现后续变化时告警，保留捕获时的版本 |

世界根目录需要可打开。暂存空间耗尽、写库失败或对象校验失败会中止备份。停服回滚前的保护备份仍执行严格读取。`verify` 验证已收录的对象，查看缺失路径需检查备份告警。

若某个模组独立写入自己的统计文件，且该文件单独恢复有意义，可在**仓库根目录**新建 UTF-8 文件 `live-independent-files.txt`。每行一个相对于世界根目录的精确文件名，使用 `/`。空行和以 `#` 开头的行忽略。每个守护进程备份任务重新读取清单。离线 CLI 按其配置读取，停服回滚前的保护备份始终严格全读。

```text
# 示例，实际部署应填写本服的路径
data/examplemod/telemetry.dat
```

声明的文件每次从源重新捕获。小文件在内存处理，整区 MCA 沿用原有缓冲，其他超过 4 MiB 的文件在仓库卷暂存一次当前文件。临时空间按最大的这类文件预留。提交前复核目录成员和文件版本。Windows 对具有共享写句柄的文件额外比对内容摘要。

各文件的复核有先后顺序。文件系统时间精度、内存映射写入和最后一次检查以后的写入都限制在线观察能力。`level.dat` 与区块、SQLite 主库与 WAL、模组跨文件事务都需要同一应用保存点。遇到这些数据仍在变化，应让写入方提供明确的保存完成信号，或正常停服后备份。把每个文件分别加入清单无法提供这组数据的事务一致性。

Prime Backup 1.14.0 的 `blob_allocator.py` 对 `BlobFileChanged` 总共尝试三次。它的 `mutating_file_patterns` 默认空，支持 gitignore 风格匹配。直接 blob 和分块 blob 的创建器对匹配项及最后一次尝试选择复制路径。Vault 采用相同的单文件尝试上限，另对上述原版玩家统计采用内建规则。模组例外只接受精确路径，捕获副本会与源文件逐字节比较。PB 的 `creation_skip_missing_file` 是单独的配置，默认关闭。

## Prime Backup 1.14.0 源码核对

核对版本为 TISUnion/PrimeBackup 的 `45669a2`。下表列出会改变值班操作或恢复结果的差异。

| PB 实现位置 | 接入 Anvil Vault 时的处理 |
| --- | --- |
| `mcdr/task/backup/create_backup_task.py`、`mcdr/mcdr_entrypoint.py`、`config/server_config.py` | 沿用三条默认保存完成正则和 10 分钟默认超时。PB 把恢复自动保存放在 `finally`，还会在停服事件中唤醒保存等待。本插件将停服视为进程状态改变，并按 AVP2 成功回执决定何时恢复写入 |
| `mcdr/task/backup/restore_backup_task.py` | 沿用固定目标、确认、可中止倒计时及原本停服则保持停服。PB 的回滚前临时备份可配置。Vault 由 Rust 强制创建 `rollback-protection` 并在回执中返回 ID |
| `config/backup_config.py`、`config/restore_config.py` | PB 的 `targets`、`ignore_patterns`、`retain_patterns` 会影响哪些目录被备份、哪些现有文件在恢复时保留。Vault 回滚切换整个配置的世界目录，当前目录中仅靠 PB 规则保留的文件会随旧世界一起移走。导入后先恢复到隔离目录，核对是否有 `world/` 外层或多个目标，之后再对生产目录执行 `back` |
| `types/backup_filter.py`、`mcdr/task/backup/{list_backup_task,delete_backup_task}.py` | PB 有 temporary、hidden、protected 等独立标签。默认列表和裸回滚使用不同过滤规则，protected 可阻止删除。Vault 的 PB 导入保留时间（秒）及备注（PB 的纳秒精度不保留，同秒以 Vault ID 排序），类型为 `imported`。原标签和 creator 未进入快照元数据。导入记录会出现在默认列表及裸回滚候选中，但未启用导入回滚开关时只提示该 ID，不会停服。删除无法代为执行旧 protected 策略。按导入报告中的 **Vault ID** 操作 |
| `mcdr/crontab_job/scheduled_backup_job.py` | 实现间隔、停服跳过、手动后重置、可选活动检测及最后一人离开后的备份。PB 还支持 cron、有效玩家规则和任务重试配置。插件这里按所有加入、离开事件计数 |
| `mcdr/command/commands.py`、`config/command_config.py` | 对齐常用命令与权限，确认和取消要求原发起者仍有 2 级权限。`prune`、标签编辑、PB fileset/blob 管理、高级过滤和 fail-soft 恢复没有映射到聊天命令。PB 的文件块与 pack 解析由独立的 [直接导入器](PRIME_IMPORT.md) 负责 |

## 开发与复测

从仓库根目录、在装有 MCDR 的 Python 环境中运行。

```text
python -m mcdreforged pack -i mcdr -o dist --ignore-patterns "**/__pycache__/**" "*.pyc"
python tests/test_mcdr.py -v
python tests/mcdr_smoke.py PATH_TO_ANVIL_VAULT dist/AnvilVault-v0.2.0.mcdr
```

聊天中的快捷操作使用填入命令而非直接执行：玩家需要按回车发送，写操作仍走原权限、固定 ID、确认和回滚前检查。

烟测在临时目录创建真实仓库，启动 Rust 守护服务，由真实 MCDR 加载打包好的插件，驱动一个读写标准输入输出的模拟游戏进程。测试覆盖玩家聊天与权限、备份备注、确认取消、文件回滚、保护快照、整库校验和删除。单元测试覆盖不正常退出、掉线重发、重载、错误回执和最后一名玩家离开。目标 Minecraft 发行版、模组的写盘完成时点和本地化日志需在该服务端演练。
