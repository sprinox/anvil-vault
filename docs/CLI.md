# 命令行使用与维护

下文用 `REPO` 表示备份仓库，`SOURCE` 表示源目录，`ID` 是 `backup` 成功后输出的备份号。示例中的命令名在 Windows PowerShell 下可写作 `.\anvil-vault.exe`。

所有命令的 `REPO` 都可以省略，默认用**当前工作目录**下的 `anvil-vault-repo`，不是可执行文件所在目录。只有 `init` 创建新仓库；其余命令找不到仓库就报错，不会另建一个。指定仓库时，原有位置参数写法不变，也可以在子命令后写 `--repo PATH`。例如：

```text
anvil-vault init
anvil-vault start world
anvil-vault ctl world-info
anvil-vault ctl --repo D:\mc-history world-info
```

`ctl` 省略仓库时，紧随其后的词是控制命令。如果仓库目录叫 `jobs`、`health` 或以 `world-` 开头，用 `ctl --repo jobs health` 或 `ctl ./jobs health` 明确指定。路径以 `--` 开头时也请加 `./` 前缀。定时任务和启动器建议使用绝对仓库路径，避免切换工作目录后选错库。

## 从源码构建

在项目根目录使用 Rust stable，执行 `cargo build --release --locked`。Windows 使用 MSVC 工具链，生成 `target/release/anvil-vault.exe`；Linux 和 macOS 生成 `target/release/anvil-vault`。Windows 构建使用静态 CRT。Linux 如需静态版本，使用 `x86_64-unknown-linux-musl` 目标和 musl C 工具链。`main` 预发布和版本标签发布在各平台产物与 MCDR 插件打包成功后执行。完整测试独立运行，结果见同一提交的 `checks`。[发布配置](../.github/workflows/check.yml) · [测试配置](../.github/workflows/tests.yml)

## 备份和校验

| 命令 | 什么时候用 |
| --- | --- |
| `init REPO` | 首次创建仓库。目标目录不能已存在；旧测试库不能就地升级。 |
| `backup REPO SOURCE --note "备注"` | 创建一版备份。备注可省略。离线命令读取源文件内容，不以大小和修改时间代替读取，但不会再次校验所有已经存过的数据。 |
| `backup REPO SOURCE --strict` | 在提交前解码并校验本版用到的数据，包括复用的内容及差分基线。失败不新增备份；不检查与本版无关的历史。 |
| `list REPO` / `snapshot-info REPO ID` | 前者列出备份号和 Unix 秒时间戳；后者可看某一版的备注与类型。 |
| `scrub REPO` | 顺序读完已发布的所有物理帧并检查帧边界和校验和，包括混合卷中的死帧；不解码快照、不回收、不修复。与 `verify` 互补。 |
| `verify REPO` | 校验整个仓库的内容、索引和引用关系。能发现损坏，但不能替代放在另一块硬盘上的副本。 |

脚本可以从 `backup` 的标准输出读取备份号。诊断信息写到标准错误；命令失败时返回非零退出码。要备份仍在运行的服务器，请使用[服务的保存流程](SERVICE.md)，不要直接对正在写入的世界执行离线备份。

## 恢复和清理

- `restore REPO ID NEW_FOLDER` 在目标旁边的临时目录内还原并校验文件，成功后才改名。目标不能已存在，父目录必须存在且位于仓库外；进程被强制终止可能留下 `.anvil-restore-*` 临时目录。
- `restore REPO ID NEW_FOLDER --durable` 额外同步文件和目录，适合要求恢复结果落盘后才返回的场景。如果提示 `restore was published; final parent sync failed`，说明目标已经可见，但最终目录项的持久性未确认。先检查目标，不要覆盖重试。
- `delete REPO ID` 删除一版；`delete-range REPO FIRST LAST` 删除闭区间内仍存在的版本。删除会先核对引用，核对失败则回滚。批量删除用 `delete-range`，不用反复核对全库。其他版本仍用到的内容会保留。
- 删除后占用空间没有立即降下来，可用 `space REPO` 查看，再用 `compact REPO` 整理。索引丢失、异盘复制和中断后的恢复步骤见[仓库维护指南](ARCHIVE.md)。
- 提示 `repository busy` 时，等冲突的作业退出后再试。读取任务可以并行，写入和维护需要独占；不要手动删除 `vault.lock` 来解锁。

恢复的内容是普通文件的字节、路径和空目录，不包括 ACL、文件时间戳、硬链接关系和 NTFS 备用数据流。备份遇到符号链接、Windows 重解析点或特殊文件会报错。文件名还必须能在目标文件系统上表示，例如，源目录中仅大小写不同的两个名字可能无法在目标目录中共存。

## 压缩和内存

`init` 会生成 `vault.conf`。默认使用 `compression=zstd` 和 `workers=auto`。更改配置只影响之后的备份；读取旧版本不必改回当时的设置。

- `compression` 还可选 `lzma2`（用更多编码时间换取压缩空间）和 `store`（保留去重，不压缩新数据）。`preprocess=exact-zlib` 的用途和 MCA 无法识别时的处理见 [MCA 写入与还原](V3_REVIEW_GUIDE.md#4-mca-写入与还原)。
- 要临时调整内存预算，可用 `backup REPO SOURCE --memory-mib 4096` 或 `verify REPO --memory-mib 4096`。预算用于规划缓冲区和并行度，不是进程内存的硬上限。线程数、默认预算和服务的跨版本缓存见[并行度和 MCA 缓存](SERVICE.md#备份并行度和-mca-缓存)。

离线备份、后台服务和 Prime Backup 导入共用仓库根目录的 `vault.conf`。下面四项都可以省略；要改哪项，就在配置文件中取消该行注释并修改数值。

| 配置项 | 默认 | 可设范围 | 用在哪里 |
| --- | ---: | --- | --- |
| `zstd_level` | 16 | 1–19 | 普通块的 Zstd 压缩，以及 MCA 分块路径的 XOR 差分补丁 |
| `zstd_region_level` | 16 | 1–19 | 整个 MCA 的独立帧、差分帧，以及原字节的 Zstd 回退 |
| `lzma2_preset` | 5 | 0–9 | 选用 LZMA2 时的普通块，包括未走整区编码的 MCA 块 |
| `lzma2_region_preset` | 5 | 0–9 | 选用 LZMA2 时的整区独立帧和差分帧 |

**怎么选：** 默认值偏向省空间。如果在线备份的关自动保存时间比空间更重要，可以先试 `zstd_level=5`、`zstd_region_level=12`。做离线归档且只追求体积，本次各自算法测得最小的是 Zstd `19/19`、LZMA2 `6/6`。这些不是对所有存档的保证；实测体积、耗时、峰值内存和复现命令见[编码参数对照实验](benchmarks/codec-levels-20261130.md)。

即使选 LZMA2，XOR 补丁和整区压缩回退仍使用对应的 Zstd 等级。设置不会强制小世界改用整区或 LZMA2，也不会重压已经去重命中的内容。新旧等级写出的帧可以出现在同一版备份中；`verify` 和 `restore` 不需要原配置。
