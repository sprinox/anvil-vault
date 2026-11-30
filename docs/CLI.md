# 命令行使用与维护

下文用 `REPO` 表示备份仓库，`SOURCE` 表示源目录，`ID` 是 `backup` 成功后输出的备份号。示例中的命令名在 Windows PowerShell 下可写作 `.\anvil-vault.exe`。

## 从源码构建

在项目根目录使用 Rust stable，执行 `cargo build --release --locked`。Windows 使用 MSVC 工具链，生成 `target/release/anvil-vault.exe`；Linux 和 macOS 生成 `target/release/anvil-vault`。Windows 构建使用静态 CRT。Linux 如需静态版本，使用 `x86_64-unknown-linux-musl` 目标和 musl C 工具链。各平台的构建和检查命令见 [CI 配置](../.github/workflows/check.yml)。

## 备份和校验

| 命令 | 什么时候用 |
| --- | --- |
| `init REPO` | 首次创建仓库。目标目录不能已存在；旧测试库不能就地升级。 |
| `backup REPO SOURCE --note "备注"` | 创建一版备份。备注可省略。离线命令读取源文件内容，不以大小和修改时间代替读取，但不会再次校验所有已经存过的数据。 |
| `backup REPO SOURCE --strict` | 在提交前解码并校验本版用到的数据，包括复用的内容及差分基线。失败不新增备份；不检查与本版无关的历史。 |
| `list REPO` / `snapshot-info REPO ID` | 前者列出备份号和 Unix 秒时间戳；后者可看某一版的备注与类型。 |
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
