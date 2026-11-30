# Linux 内存分配器实测：常驻备份与 Prime Backup 直接导入（2026-11-30）

**结论：常驻服务要给 Java 留内存，可以单独试 jemalloc；一次性导入保留系统分配器。** jemalloc 的强项不是降低执行峰值，而是工作结束后的驻留内存。其他两种分配器在这个样本上有小幅的耗时收益，但付出的内存代价比收益更明确。没有更改生产默认值或增加运行时依赖。

下表是同一负载三次的中位数。时间为秒，内存为 MiB；「备份后」「校验后」是同一常驻服务各空闲 10 秒的 RSS，而不是新开一个进程测的。

| 分配器 | 导入耗时 | 导入峰值 | 常驻四次备份总耗时 | 常驻全程峰值 | 备份后 | 校验后 |
|---|---:|---:|---:|---:|---:|---:|
| 系统 glibc | 11.59 | 598 | 12.21 | 608 | 298 | 194 |
| mimalloc | 11.10 | 915 | 11.84 | 911 | 391 | 571 |
| jemalloc | 11.36 | 611 | 12.97 | 616 | **144** | **16** |
| gperftools TCMalloc | 11.22 | 713 | 11.90 | 781 | 777 | 781 |

- **常驻内存：** 四组的业务缓存完全相同（备份后均为 124,448,768 字节，即 118.68 MiB；校验后均为 0）。jemalloc 备份后 RSS 比 glibc 低 **52%**，校验后低 **92%**；三轮备份后分别落在 142.02–149.21 MiB（jemalloc）和 298.37–298.46 MiB（glibc）。代价是四次备份中位总耗时多 **0.76 秒 / 6.3%**，且全程峰值没有降低。mimalloc、TCMalloc 在校验后仍占用数百 MiB；说明缓存计数归零不代表进程的 RSS 回到初始值，不能仅凭一个空闲点判定泄漏。
- **导入：** 三种替代方案都没有压低峰值。mimalloc 的中位数最快，比系统少 **0.49 秒 / 4.2%**，峰值却多 **317 MiB / 53%**；TCMalloc 少 **0.37 秒 / 3.2%**，多 **115 MiB / 19%**。jemalloc 的导入时间范围 **11.26–11.75 秒**，与 glibc 的 **11.44–11.63 秒**重叠，峰值反而高约 13 MiB。若优先在给定内存里完成导入，不值得为这点时间替换系统分配器。
- **退出与数据：** 在这 12 次原生导入里，从最后一条 `imported` 到进程退出实测 **2.8–53.0 毫秒**。24 个仓库的四版内容根均相同，最终恢复的路径和每个文件 SHA-256 均匹配；每个仓库的 `.avp` 分卷逻辑字节合计均为 **31,036,497**。完整的逐轮时间、内存和内容根见 [原始 JSON](allocators-linux.json)。

## 测的是什么

- 基线为 Anvil Vault `1096a2d`，`cargo build --release --locked`，rustc 1.97.1。Ubuntu 26.10 x86-64 虚拟机、内核 7.3.0-10-generic、ext4；宿主 CPU 型号为 Ryzen 5 7640HS，虚拟机可见 10 vCPU、3.27 GiB RAM、无 swap。用 `taskset -c 0-3` 让四种方案都只看到相同的 4 个可用 CPU，仓库配置 `workers=4`、`memory_mib=1536`、`mca_cache_mib=128`。worker 数是上限，不是要求编码器始终启动 4 个线程。
- 同一个 release 二进制，分别用 glibc `2.44-1ubuntu2`、mimalloc `3.5.0+ds-1`、jemalloc `5.3.1-2`、gperftools TCMalloc `2.18.1-1`（完整的 `libtcmalloc.so.4`，不是 `libtcmalloc_minimal`，也不是另一个 `google/tcmalloc` 实现）。仅对子进程设置 `LD_PRELOAD`，不改系统默认，也没有开启额外的分配器调参或主动 trim。跑之前用 `LD_DEBUG=bindings` 检查被测二进制的 `malloc/calloc/free/realloc/posix_memalign` 确实解析到预期库，实际库名和二进制 SHA-256 在原始结果里。
- 样本取自真实服务器世界的 `3826 / 3827 / 3832 / 3838` 四版地形；为这个实验构造的 PB v4 源不是生产库的整库副本。每版 4 个有变动的大 MCA，加上同一初版 MCA 的 34 个不变文件名；每版共 38 个文件、340.71 MiB 逻辑数据，四版共 16 个唯一的未压缩 loose blob。四版均有完整 base fileset、空 delta。常驻测试用临时世界硬链接这些 blob，只替换发生变化的文件名，不原地写入输入。在这个工作负载下，同一内容的别名共享源 inode，不模拟 34 份独立冷读。
- **导入**：测原生 `prime-import-db` 从启动到进程真正退出的墙钟时间。另记最后一条 `imported` 进度到退出的时间。仓库初始化、Python 外层打包工具、事后的 `verify`、恢复、生成 JSON/CSV 报告都不在此时间内。
- **常驻**：同一个 `serve` PID，经真实 Unix socket 依次提交四次 `world-submit … saved backup`，等待 `done` 后 `world-release`。报告四个请求墙钟之和（含本地控制客户端，不含准备输入）；Linux 使用 `unix_tracking=full`，不混入监听器调度差异。第四次完成后读取 `watch` 的 `mca_cache_bytes`，空闲 10 秒采样 RSS；再在**同一 PID** 内运行完整 `verify`，确认业务缓存字节数变为 0，再空闲 10 秒采样。不把 `verify` 视为释放内存的运维建议，它本身也要分配内存。
- 峰值是 Linux `wait4` 返回的进程生命周期最大 RSS，不是定时采样的最大值；常驻峰值含最后一次 `verify`。空闲点读取 `/proc/PID/smaps_rollup`，原始文件同时保留 RSS、PSS、匿名页和私有脏页，单位 KiB。应用上报的缓存是逻辑字节数，和内核 RSS 是两种口径，不能把整个 RSS 都解释为内存泄漏或尚未完成的工作。
- 所有组合串行，每次新建临时空仓，轮换分配器顺序；第二轮先常驻后导入。输入在计时前做过哈希，不清系统文件缓存。每个组合 3 次，共 24 次。每个仓库都执行完整 `verify`，把最后一版恢复到新目录并逐文件比路径和 SHA-256，同时逐版比较全部案例的四个快照内容根。三个时间样本不做显著性推断，尤其不能据此承诺 1–3% 的速度优势。

## 如何复测

需要 Python 3.11+、动态链接 glibc 的 Linux release 二进制、这三种分配器的共享库。只在离线、可丢弃的样本上测试；`scratch` 与 `prime-fixture` 要在同一文件系统（用于硬链接），二者目录分开，结果文件必须是新文件。

```sh
cargo build --release --locked
# 这里传 region 目录本身，版本按时间顺序；可用 --names 指定各版都存在的 MCA。
python3 tools/bench_allocators_fixture.py prime-fixture \
  /samples/3826/region /samples/3827/region /samples/3832/region /samples/3838/region
mkdir -p scratch
taskset -c 0-3 python3 tools/bench_allocators.py \
  target/release/anvil-vault prime-fixture scratch rows.json \
  --mimalloc /usr/lib/x86_64-linux-gnu/libmimalloc.so.3 \
  --jemalloc /usr/lib/x86_64-linux-gnu/libjemalloc.so.2 \
  --tcmalloc /usr/lib/x86_64-linux-gnu/libtcmalloc.so.4 --repeat 3 --idle 10
```

辅助脚本只往新目录写，生成最小的测试用 PB 数据库；不会改服务器世界或用户的 PB 库。原测从既有的同构测试库保留 PB ID `1/2/7/13`，数据库 SHA-256 为 `b2ed8f5d82ccef164236a3e2eed3098f8f0972d35e63e85ccbebecf3ae037694`。辅助脚本重建时给四版连续编号；已用原始 MCA 核对，四版全部的路径和内容哈希与原测输入相同，重建的 SQLite 字节指纹不要求相同。

要在相同类型的 Linux 机器上试用，**只给 Anvil Vault 服务进程**指定分配器，例如 `env LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libjemalloc.so.2 ./anvil-vault serve REPO WORLD`，替换为本机实际路径。不要设在系统全局或 Java/MCDR 的父进程上；回退时正常停服，去掉这个环境变量再启动。仓库格式不变。

**边界：** 本次不是千版导入、PB pack/chunk 解压、长时间内存压力或多天运行测试，也没有测 Windows 静态 CRT 的导入 EXE 和 macOS。若目标是解释 Windows 上最后释放 8 GiB 或单核不退出，应在该 EXE 和对应 PB 序列上分别采样原生导入子进程与外层报告/校验进程；Linux 的最后一条进度到退出的耗时不能回答那个问题。
