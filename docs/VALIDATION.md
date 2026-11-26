# 验证记录 · 2026-11-25

本机 Windows x64，AMD Ryzen 5 7640HS，Rust 1.100.0，release 构建。所有体积均为命令退出后仓库全部文件的逻辑字节数。Prime Backup 数值来自同一工作区先前的同输入对照，版本 1.14.0，提交 `45669a2eecff54e05c4e91f381dcba9a9e2f2a6a`。对照启用了 MCA 分块、Zstd 和 BLAKE3。配置见 `benchmarks/prime-config.json`。运行时间受主机负载和系统文件缓存影响。

| 同一批版本 | Anvil Vault | Prime Backup | 节省 |
| --- | ---: | ---: | ---: |
| 真实存档 3826 首版 | 920,281,106 B | 998,092,566 B | 7.80% |
| 真实存档 3827–3838 增量合计 | 422,559,744 B | 580,405,601 B | 27.20% |
| 真实存档保留全部 13 版 | **1,342,840,850 B** | **1,578,498,167 B** | **14.93%** |
| 受控存档保留全部 5 版，Zstd | 2,453,522 B | 10,233,047 B | 76.02% |
| 同一受控存档，LZMA2 | 2,416,659 B | 10,233,047 B | 76.38% |

真实首版输入 1,489,219,207 B，含 1,175 个普通文件。首版备份用时 61.22 秒，后续 12 次为 3.09–21.99 秒，中位数 11.93 秒。13 版均从仓库恢复到新目录，逐一比对全部目录、路径和普通文件的 SHA-256。整库 `verify` 也已通过。真实仓库写入测试和发布构建的恢复时间分别记录在 [入库数据](benchmarks/real-zstd.json) 和 [逐版恢复数据](benchmarks/real-restore.json)。入库记录的 `restore_s=null` 表示该轮跳过恢复，最终的全部 13 次恢复另行记录。

受控存档默认 Zstd 的首版约 2.7 秒。LZMA2 首版约 9.0 秒，5 版全库比 Zstd 再小约 1.5%。因此保留 Zstd 作为默认配置。两种配置下均恢复并独立校验了全部 5 版。[Zstd](benchmarks/controlled-zstd.json) · [LZMA2](benchmarks/controlled-lzma2.json)

## 规模和故障测试

| 场景 | 实际操作与结果 |
| --- | --- |
| 10,001 次提交 | 每次调用实际备份例程，独立落盘事务，每 100 版改变一个小文件。最终为 202 个共享对象和 1,339,392 B 的数据库。末次测试追加共 31.99 秒。单事务删除 2–10,000 共 9,999 版耗时 27.15 毫秒，保留的 1 和 10,001 均按字节恢复。 |
| 强制终止备份 | 128 MiB 随机数据写入时，在数据库增长至少 8 MiB 后杀进程。重新打开后只有旧版，校验及恢复通过。重试成功。 |
| 强制终止批量删除 | 回滚日志大于 8 KiB 时杀进程。重新打开后所有 3 版仍在，整库校验和末版独立 SHA-256 比对通过。 |
| 分配内存失败 | 在已有仓库内，用 Windows Job Object 将备份进程提交上限定为 16 MiB，追加真实存档。编码器报告内存分配失败，命令退出码为 1。重开后只有原快照，203 个对象通过校验。 |
| 空间耗尽 | 通过 SQLite `max_page_count` 产生真实 `SQLITE_FULL`，退出连接后再次打开，原快照的校验与恢复通过。 |
| 损坏检测 | 修改现存快照根帧的存储封签。校验失败，恢复失败，目标路径保持空缺。 |
| 引用和边界 | 检查多页文件与多页目录、重复块、空目录、删除中间版、删除完整基块所在的初始版本，以及 `VACUUM` 后的恢复。 |

受控首版输入 35,684,657 B，发布程序备份的 Windows 峰值工作集 14,098,432 B，峰值提交量 13,352,960 B。对应仓库的 `verify` 峰值工作集 10,219,520 B。最终解码器恢复全部 13 版时，每版耗时 33.49–44.06 秒，中位数 37.85 秒，峰值工作集最高 25,620,480 B。本文的容量公式用于工作缓冲区。极小输入的整进程还需计算运行时的固定内存。

## 可执行文件与测试范围

- Windows x64 发布程序实际执行了以上测试。`dumpbin /dependents` 仅列出 `kernel32`、`ntdll`、`bcryptprimitives` 和 Windows 同步 API 库。格式化和 Clippy 的 `-D warnings` 检查通过。
- Linux x86-64 通过 Windows 上的交叉工具链构建。ELF 机器号 62，没有解释器段或 `DT_NEEDED` 项。
- macOS arm64 交叉构建生成 Mach-O arm64，最低系统版本 11.0，带链接器代码签名，仅引用 `/usr/lib/libSystem.B.dylib`。本机没有 Xcode SDK，使用 Zig 的系统库描述链接。CI 提供 macOS 原生工具链构建路径。
- 目标 N100 机械盘吞吐、Apple M4 原机运行和真实硬件断电仍待实机验证。故障测试覆盖已写盘时强制终止、编码器内存耗尽和事务磁盘空间不足。

## 复测

### 常驻服务：2026-11-26 本机 Windows / NTFS

在临时仓库和世界副本中，通过独立管理器 JVM、可停止并重启的测试服务器 JVM（JDK 25，`--release 17`）驱动 Release 二进制。验证保存后才提交、超时保持停写、陈旧回执拒绝、重试不重复开启保存、停服后切换、从保护快照独立恢复和保护失败保持原世界。未连接真实 Paper/Fabric；游戏端回调仍需按实际服务器实现。

在包含 `world/region/r.-1.-1.mca` 副本的 AVP2 测试中，第二次服务备份复用两个文件 **4,468,736 B**，重读测试服务器 flush 改写的 5 B `level.dat`。这是逻辑内容读取，不含枚举、元数据或仓库 I/O。同大小同 mtime 覆写、替换、创建/删除、长期开启的写句柄和可写映射均与强制全读根键比对，并验证恢复的变化文件。

Rust 单测在测试专用检查点终止子进程：备份提交后丢回执，重启读回原快照号；保护提交后反复中断，仅复用同一个保护版本；在两次改名之间或切换后回报之前中断，保留切换意图，人工处置后仍不回报 `done`。这些不是硬件掉电试验。日志间隙、日志替换和游标倒退使用合成元数据测试。

```text
python tools/service_check.py target/release/anvil-vault.exe --region ../world/region/r.-1.-1.mca
```

### 备份引擎

从项目根运行。后两条依赖研究工作区保留的样本和 Prime 结果 CSV。输出目录必须是新目录。

```text
cargo test --release --locked -- --include-ignored --nocapture
python tools/crash_check.py target/release/anvil-vault.exe
python tools/sequence.py target/release/anvil-vault.exe ../runs/fixture-v2 ../runs/controlled/results.csv bench-output/new-fixture
python tools/sequence.py target/release/anvil-vault.exe ../test_data/tmp ../runs/real-auto/results.csv bench-output/new-real
```
