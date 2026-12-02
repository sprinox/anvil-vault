# MCDR 前端与 Prime Backup 对齐说明

Anvil Vault 插件让玩家和控制台使用 `make`、`list`、`back` 管理同一个 Rust 仓库。插件跟随 MCDR 运行，停掉游戏 JVM 后仍能等待回滚回执。世界数据、历史导入和回滚前保护备份均由 Rust 处理。

## 安装与首次验证

1. 准备 MCDReforged ≥ 2.12.2、Python ≥ 3.9、与插件同一版本的 `anvil-vault`。插件只依赖 MCDR。Windows、Linux、macOS 均通过同平台的 `anvil-vault ctl` 访问本地 `service.sock`。Windows 的标准 Python 构建有的未导出 `socket.AF_UNIX`，这条路径也能工作。
2. 选定仓库和实际存档目录。仓库、MCDR 配置、插件都应在世界目录以外。对新库执行 `anvil-vault init REPO`，已有库直接执行 `anvil-vault start REPO WORLD`。运行 `anvil-vault ctl REPO world-info`，记录 AVP2 后的 32 位实例号。回滚默认启用。只做备份时用 `start REPO WORLD --no-rollback`：`!!av back` 和 `!!av back ID` 会在选择快照、请求确认、倒计时或停服之前被拒绝，不生成 `pending.json`。后端离线或不支持预检时也不会停服。原有只靠省略开关来禁用回滚的启动脚本，更新时务必补上 `--no-rollback`。
3. 把同一发布中的 `AnvilVault-v<版本>.mcdr` 放进 MCDR 的 `plugins/`，运行 `!!MCDR plugin reloadall`，或重启 MCDR。首次加载会生成 `config/anvil_vault/config.json`。填入可执行文件、仓库**绝对路径**（CLI 若使用缺省仓库，这里填它的实际绝对路径）和实例号，然后执行 `!!MCDR plugin reload anvil_vault`。专用前缀默认为 `!!av`，迁移完成后可将 `prefix` 改为 `!!pb`。
4. 执行 `!!av status`，空闲服务应显示未释放世界请求 `-`。在**世界副本**先演练 `make 演练`、`show 1`、`back 1`、`confirm`、`list --all`。核对实际文件和保护快照。备份号以 `make` 的回执为准。

MCDR 正常退出时，插件会向配置的仓库实例发送 `stop`。后端接收后停止接收新任务，按队列顺序完成已有任务并退出。只重启游戏或热重载插件时，后端继续运行。完成首次配置后，插件每次加载都会连接已运行的后端，或启动已离线的后端。自动启动使用该实例已绑定的世界目录和上次启动的回滚设置。旧服务未记录此设置时按禁用回滚启动，需要回滚时用新版 `start REPO WORLD` 手动启动一次。

最小配置示意，替换为 `world-info` 给出的实际实例号。

```json
{
  "repository": "D:/vault",
  "executable": "D:/tools/anvil-vault.exe",
  "instance": "0123456789abcdef0123456789abcdef",
  "prefix": "!!av"
}
```

请让 MCDR 直接管理前台游戏进程。支持列表启动参数的 MCDR 可使用 `start_command: [java, -jar, server.jar, nogui]`。使用包装脚本时，脚本必须等待实际 JVM 并传回它的退出码。禁用外部守护器的自动重启，以及其他插件、RCON 和定时脚本对同一世界的保存、停服、重启操作。MCDR 从非正常退出的包装器无法推断子进程是否仍在写世界。使用正确的 MCDR handler，确认它能区分玩家聊天和真正的服务端日志。

## 命令与权限

| 命令（省略前缀） | MCDR 等级 | 行为 |
| --- | ---: | --- |
| `help` | 0 | 显示用法 |
| `make [备注]` | 1 | 创建手动备份，是否逐版严格校验取决于 `verify_on_backup`，备注允许中文和空格，上限 4096 UTF-8 字节 |
| `list [页码] [--all]` | 1 | 按时间从新到旧，同秒按 ID 降序，每页 10 条。默认隐藏本库生成的回滚前保护快照。游戏内可点击编号查看详情，点击绿色 `[>]` 或红色 `[x]` 可填入回滚或删除命令（仍需按回车，并通过原有权限和确认）。翻页按钮同样填入命令。控制台显示可输入的翻页命令 |
| `show <ID>` | 1 | 显示快照号、本机时间、类型及备注。ID 接受 `17` 或 `#17` |
| `status` | 1 | 显示前端正在进行的操作、本地处置阶段与后端未释放世界请求号 |
| `back [ID]` | 2 | 无参数时选择最新的非 `rollback-protection` 快照。确认的是显示的固定 ID。显式 ID 可以恢复保护快照 |
| `delete <ID>` | 2 | 显示固定目标，确认后提交单快照删除 |
| `confirm` / `abort` | 2 | 只接受原发起者。可取消待确认操作和回滚倒计时。开始停服后继续由后端处理 |
| `database validate` | 4 | 通过后端 `verify` 校验整个仓库，返回快照和对象数 |

同一时刻只接受一项修改操作，包括等待确认、停服、维护和释放。重复点击给出忙提示。最多并发四项只读查询。后端在独占任务期间也可能返回 busy。AVP2 正序列出快照，界面的新到旧列表和不带 ID 的 `back` 逐页读取**元数据**。历史很长时，已知 ID 的 `show` 和 `back ID` 可以直接定位。并发的外部增删会影响翻页，部署时应只有一个世界管理器。

## 保存、回滚和定时备份

在线 `make` 等待 `save-off` 的成功日志，接着执行 `save-all flush`。它收到服务端保存完成日志才向 Rust 提交 `saved backup`。成功回执必须匹配实例、请求 UUID、操作和正整数快照号，之后才执行 `save-on`。最后等待开启自动保存的成功日志，释放世界请求。玩家聊天、控制台输入和部分匹配均不能触发确认。服务端确认后仍有异步写入时，Rust 按下述规则处理。

日常手动和自动备份默认 `verify_on_backup: false`。后端仍核对源文件并将分卷、目录与成功回执持久化，节省的是发布前逐个解码新快照可达对象的时间。已有分卷的潜在损坏可能到恢复或校验时才发现。要在每次备份中检查这些对象，在插件 `config.json` 中设置 `"verify_on_backup": true` 并重载插件。需要单独检查整库时执行 `!!av database validate`，校验期间游戏可正常自动保存。停服回滚前的保护备份始终严格校验。

回滚确认后，原本在线的服务器由 MCDR 软停。插件等待对应的 `on_server_stop`、退出码 0、PID 消失并核对进程代次。Rust 严格全读生成保护快照，再切换到目标。前端只在回执中的目标等于指定 ID 且保护 ID 大于目标时启动游戏。停服期间执行手动备份或回滚，要求本次加载的插件已观察到正常退出，并保持原有停服状态。加载插件前就已停掉的服务器可用离线 CLI 处理。保护快照只由 Rust 创建一次。

| 配置 | 默认 | 说明 |
| --- | --- | --- |
| `allow_imported_rollback` | false | PB 导入记录默认不允许通过聊天回滚。先把目标导出到临时目录，确认顶层和当前世界完全一致，再设为 true。不会自动剥掉一层 `world/` |
| `save_off_regex` / `save_on_regex` | `Automatic saving is now disabled` / `enabled`，以及 `Saving is already turned off` / `on`，允许 `System chat: ` 前缀 | 修改语言、服务端或代理后，用该服真实输出配置完整正则列表 |
| `saved_regex` | `Saved the game`、`Saved the world`、`System chat: Saved the game` | 每个表达式都对 handler 解析后的完整消息执行 `fullmatch` |
| `save_timeout_seconds` / `stop_timeout_seconds` | 600 / 180 | 每个保存确认步骤和正常停服的最长等待秒数 |
| `confirm_seconds` / `countdown_seconds` | 60 / 10 | 确认有效期和回滚停服前倒计时 |
| `interval_minutes` | 0 | 大于零启用在线定时备份，类型为 `automatic`。手动备份成功会重新计算间隔。忙、停服和待接管状态跳过本次 |
| `require_player_activity` | false | 启用后，有玩家在线或上次成功备份后有人加入、离开才备份。最后一人离开后可保存最后一次。在线热加载期间人数未知，按有活动处理，直到观察到下一次启停 |

## 故障和人工接管

`config/anvil_vault/pending.json` 在第一次改变游戏状态之前记录原实例、仓库、UUID、操作和阶段。IPC 报错按原 ID 原参数有限重试。超时、错误回执、插件重载或后端重启后遇到不确定状态，前端保留记录并阻止新修改。它不会根据旧的 `done` 自动恢复游戏。重启 MCDR 时须避免其默认自动启动游戏，必要时用 `mcdreforged start --no-server-start`。

1. 暂停定时器和其他写入方，确认旧管理器已退出。保留 `pending.json`，检查 `!!av status`、MCDR 日志与 `anvil-vault ctl REPO world-info`，核对实例、实际 JVM 和世界路径。
2. 记录中的 `prepare` 表示可能已经 `save-off` 或停服但尚未提交。`submit` 表示请求可能被接收，可用 `ctl REPO world-wait INSTANCE UUID 0` 检查。维护操作用 `world-admin-wait`。若不存在该 ID，须同时检查 `world-info` 和后端在线状态，不能只凭一次连接错误判断没有请求。
3. 对已提交的世界任务，等到终态并核对整条回执和快照。`callback` 表示 `save-on` 或启动可能已经执行。`release` 表示游戏回调已经返回。管理员应根据实际进程和保存状态决定是否需要补做回调。处理完成后，使用**同一个** ID 执行 `ctl REPO world-release INSTANCE UUID`，确认 `released`。维护任务无需 `world-release`。未提交的准备失败须由管理员在检查游戏后决定是否重新开启自动保存。
4. 确认服务没有遗留世界任务、实际状态安全后，把该次 `pending.json` **移出插件数据目录留档**。遇到 `rollback_fence` 或 `uncertain` 请先按 [AVP2 恢复说明](SERVICE.md) 检查保留目录。仅移动本地记录不会解除 Rust 的回滚保护。

## `save-all flush` 回执后的写入

`Saved the game` 允许前端发起备份。模组自己的线程仍可能写文件。守护进程按文件处理这种竞态，操作员可以从失败回执看到涉及的路径。

| 观察到的情况 | 在线备份行为 |
| --- | --- |
| 单文件读取时被截短、追加，或读前读后的版本发生变化 | 丢弃该次捕获，只重新打开和读取这个文件，含首次最多三次。成功后才把这份字节交给普通分块或 MCA 编码器 |
| 普通文件已读完，提交前发现它又变了 | 整次备份失败。重新拼接这一个文件可能使同一组世界数据跨越两次写入 |
| 有路径消失、成为特殊文件、读取出错、目录成员变化 | 备份失败。世界根目录原有的 `session.lock` 排除规则继续生效 |
| 已明确声明为独立的文件在捕获后继续原地写入 | 快照保留捕获时的内容。捕获须连续两次读到相同字节和 EOF，提交前路径仍须对应同一文件。三次捕获都不稳定同样失败 |

`players/stats/<UUID>.json` 和旧版 `stats/<UUID>.json` 在两次读到相同字节、路径与文件身份稳定、内容为完整 JSON 对象且大小不超过 4 MiB 时，可以保留捕获时的统计值。同一文件在发布前再次写入，守护进程通过 `world-warning` 返回数量和一个示例路径，插件恢复自动保存并显示告警。换文件替换、消失或目录成员变化仍会导致失败。较大或无法解析的统计文件按普通文件的发布条件处理。

若某个模组独立写入自己的统计文件，且该文件单独恢复有意义，可在**仓库根目录**新建 UTF-8 文件 `live-independent-files.txt`。每行一个相对于世界根目录的精确文件名，使用 `/`。空行和以 `#` 开头的行忽略。每个守护进程备份任务重新读取清单。离线 CLI 按其配置读取，停服回滚前的保护备份始终严格全读。

```text
# 示例，实际部署应填写本服的路径
data/examplemod/telemetry.dat
```

声明的文件每次从源重新捕获。小文件在内存处理，整区 MCA 沿用原有缓冲，其他超过 4 MiB 的文件在仓库卷暂存一次当前文件。临时空间按最大的这类文件预留。提交前再核对目录成员和各路径的文件身份，普通文件额外核对大小、修改时间和变更时间。在 Windows 上，普通文件若有常开的共享写句柄，捕获时逐字节复读，提交前再次校验其内容摘要。已有增量命中仍须参加发布前检查。复核或捕获失败时，任务保留失败原因，前端保留请求号和 `save-off` 状态，按上面的人工接管步骤处理。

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
