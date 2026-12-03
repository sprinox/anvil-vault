# AV 逐快照创建测试（Windows x64）

解压整个 ZIP，双击 `run.cmd`，输入上轮使用的完整离线 `pb_files` 副本和新的本地 NTFS 输出目录。包内自带 Python、读取 PB 源所需的依赖、AV 和历史报告。也可以在命令行运行。

```bat
run.cmd "E:\pb_files" "D:\avtest03"
```

末尾加 `--limit 3` 可以先试前三版。请给一棵回放文件树、一份 AV 仓库和末版恢复校验留足空间。输出目录必须是新目录。回放只写入变动的数据块，AV 常驻服务逐版创建快照；计时包括备份请求往返。完成后恢复 AV 末版，核对路径和每个文件的 BLAKE3。

请发回输出目录里的 `snapshots.csv` 和 `report.json`。`av_s`、`av_bytes`、`av_allocated_bytes` 和 `av_files` 分别是本轮创建耗时、仓库逻辑大小、实际分配大小和文件数，仓库大小含 `service.log`。`pb_*` 性能和体积数字来自包内 `baseline` 的旧报告，`pb_measurement=historical` 标识其来源。脚本核对源快照 ID、时间、文件数和回放变化量，再填入对应行。两轮的文件缓存状态可能不同。发生错误可查看 `report.json`、`engine.log` 和 `av\service.log`。

## 随机还原 20 版

`run.cmd` 在创建测试完成后继续还原 20 个不同的快照。用 `--limit` 试跑时，如果创建的版本少于 20，就还原全部。每次只向新建的空目录还原一版，校验后立即清理。按一个最大世界的体积为还原阶段预留临时空间。

如果已经有上一轮创建的 AV 仓库，可以直接双击 `restore.cmd`，选择包含 `av`、`snapshots.csv`、`report.json` 的回放输出目录。旧报告会提示输入原始离线 `pb_files` 的路径。也可以指定路径或换一组随机快照。

```bat
restore.cmd "D:\avtest03" --source "E:\pb_files"
restore.cmd "D:\avtest03" "D:\restore-new" --source "E:\pb_files" --seed 42 --count 20
```

本包完整回放 263 版时，默认复用 2026-12-02 随机抽取的 20 个源版本及顺序。AV 每版重新计时，从启动还原命令到退出。PB 耗时取自当天的还原测试，当时 PB 创建库时启用了分块、关闭了文件属性复用。指定其他种子时，仅对有同版历史记录的行填入 PB 耗时。若选择旧的 PB/AV 双库回放目录，`restore.cmd` 会逐版交替先后顺序，实测两边。

AV-only 还原后从原始 PB 数据库读取该版清单，核对路径、空目录、文件长度及逐文件内容哈希。校验和清理都在计时之外。结果保存在回放输出目录旁的 `restore-日期-时间` 目录。请发回其中的 `restores.csv` 和 `restore-report.json`。逐版 CSV 标明 PB 耗时的来源，只有所选各版都有 PB 耗时时才汇总两边的总耗时。JSON 也记录了创建和还原使用的 AV 程序哈希，可以识别跨版本复测。
