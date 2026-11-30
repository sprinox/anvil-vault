# Anvil Vault

用于 Minecraft Java 存档和普通目录的增量备份命令行程序。每个版本有独立的目录树根，可以直接恢复、删除首版或中间版本。恢复保留普通文件的完整字节、路径和空目录，包括 MCA 头、未使用扇区和文件尾。

**仓库只支持 v3 分卷格式。** 本程序不会读取、升级或改写 v1/v2 单库。请保留旧库原件，在新目录 `init`，再从原始世界备份或导入独立的 Prime Backup 历史。

## 使用

在 Windows 的 PowerShell 中运行下列示例。`init` 创建一个新目录，`backup` 成功后输出递增的版本号。仓库和存档应位于互不包含的目录。复制存档时先停服或使用文件系统快照。程序会检查扫描期间的大小、修改时间及目录变化，但运行中的游戏仍可能产生跨文件的时间差。

```powershell
$vault = '.\target\release\anvil-vault.exe'
& $vault init D:\mc-history
& $vault backup D:\mc-history D:\server\world
& $vault list D:\mc-history
& $vault restore D:\mc-history 1 D:\restore\world-v1
& $vault verify D:\mc-history
```

恢复目标的父目录须已存在，目标目录须为新目录。程序在同级临时目录里重建并校验所有内容，成功后一次改名。`list` 输出版本号和 Unix 秒时间戳。命令失败返回非零退出码。

| 命令 | 行为 |
| --- | --- |
| `delete REPO 17` | 删除第 17 版，回收该版本独占的数据。 |
| `delete-range REPO 17 95` | 删除闭区间内仍存在的版本。合并相同根的引用变化，只执行一轮垃圾回收。空区间报错。 |
| `compact REPO` | 继续中断的分卷回收，并收缩 SQLite 索引。 |
| `rebuild-index REPO` | 从已发布目录和数据分卷重建丢失或损坏的索引，完整校验后安装。 |
| `verify REPO` | 校验所有保留版本、数据库结构、压缩帧、还原数据、目录图及包括差分基块在内的引用计数。 |

支持普通文件、目录以及可在目标文件系统表示的 UTF-8 名称。符号链接、Windows 重解析点、特殊文件或不安全名称会使本次备份失败。ACL、时间戳、硬链接关系和 NTFS 备用数据流不属于恢复格式。不同文件系统的大小写或 Unicode 名称碰撞会使恢复失败，目标目录仍保持未发布状态。

## 压缩与资源

`init` 会写入 `vault.conf`。可以在两次备份之间修改设置。历史帧携带解码所需的信息，恢复和校验均独立于当前配置。

```ini
compression=zstd
preprocess=exact-zlib
workers=auto
# memory_mib=4096
# mca_cache_mib=512
```

- `compression` 可选 `zstd`、`lzma2`、`store`。Zstd 是日常默认值。LZMA2 使用内置编码器，适合愿意多花首版时间来换空间的情况。`store` 保留块去重，关闭新数据的压缩与差分。
- `preprocess=exact-zlib` 对 MCA 中能逐字节重压的区块保存可逆配方。`off` 跳过这一步，可缩短首版编码和以后的恢复时间。更换配方前，已有帧仍照常可读。MCA 块的单层 XOR 差分在两种预处理设置下均可使用。
- `workers=auto` 按可用逻辑核心和内存预算分配编码线程，也可用 `workers=1..16` 限制并行数。每次处理 256 KiB 数据，单帧中间表示最多 2 MiB。元数据扫描、目录排序和完整性校验使用磁盘临时表。恢复随着已写出的数据量逐步增加到最多 4 个解码线程。
- 默认备份内存预算取两倍存档大小与 4 GiB 的较小值。可在 `vault.conf` 设置 `memory_mib`（至少 256 MiB），或用 `backup REPO SOURCE --memory-mib 4096` 临时覆盖。常驻服务可用 `mca_cache_mib` 控制跨备份 MCA 缓存，见 [服务文档](docs/SERVICE.md#备份并行度和-mca-缓存)。小存档自动降级到单线程或原样存储。该值是缓冲区和并行度的预算。整进程还有可执行文件、运行库、线程栈和 SQLite 的固定开销。空目录的公式上限为 0，任何进程都无法满足，因此没有对任意输入作进程 RSS 硬上限保证。实测峰值见验证报告。

## 中断与维护

v3 将编码对象写入 `packs/` 下的分卷，CLI、Java 后台和 Prime 导入共享该布局。`CURRENT.avc` 记录已提交的快照和卷边界，`vault.db` 保存可重建的索引。外部备份应取得一致的目录副本。[v3 格式、重建与复制步骤](docs/ARCHIVE.md)。

恢复进程被强制终止时，输出父目录可能留下 `.anvil-restore-*` 临时目录。已提交的备份仍在仓库中。`verify` 可以发现内容损坏；发生介质损坏时，需要从独立副本修复。

## 构建

使用 Rust stable，保留 `Cargo.lock` 并从项目目录执行。Windows 使用 MSVC 工具链，`.cargo/config.toml` 已启用静态 CRT。SQLite、Zstd、zlib 和 LZMA2 随程序链接。运行时只需要发布的可执行文件和操作系统自身的库。

```text
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --release --locked -- --include-ignored
cargo build --release --locked
```

Linux 全静态目标使用 `x86_64-unknown-linux-musl` 和 musl C 工具链。Apple Silicon 原生目标为 `aarch64-apple-darwin`，保留 macOS 要求的系统动态库。CI 包含 Windows、Linux 和 macOS ARM 构建与测试，以及 Linux musl 的 ELF 检查。本机验证范围见报告。

- [当前存储格式、数据库结构与事务](docs/V3_REVIEW_GUIDE.md)
- [Prime Backup 全历史导入](docs/PRIME_IMPORT.md)
- [Java 主动备份、Unix Domain Socket 通信与回滚前保护快照](docs/SERVICE.md)
- [基准、故障注入与验证边界](docs/VALIDATION.md)
