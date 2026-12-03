# AV 逐快照创建测试（Windows x64）

解压整个 ZIP，双击 `run.cmd`，输入上轮使用的完整离线 `pb_files` 副本和新的本地 NTFS 输出目录。包内自带 Python、读取 PB 源所需的依赖、AV 和历史报告。也可以在命令行运行。

```bat
run.cmd "E:\pb_files" "D:\avtest03"
```

末尾加 `--limit 3` 可以先试前三版。请给一棵回放文件树、一份 AV 仓库和末版恢复校验留足空间。输出目录必须是新目录。回放只写入变动的数据块，AV 常驻服务逐版创建快照；计时包括备份请求往返。完成后恢复 AV 末版，核对路径和每个文件的 BLAKE3。

请发回输出目录里的 `snapshots.csv` 和 `report.json`。`av_s`、`av_bytes`、`av_allocated_bytes` 和 `av_files` 分别是本轮创建耗时、仓库逻辑大小、实际分配大小和文件数，仓库大小含 `service.log`。`pb_*` 性能和体积数字来自包内 `baseline` 的旧报告，`pb_measurement=historical` 标识其来源。脚本核对源快照 ID、时间、文件数和回放变化量，再填入对应行。两轮的文件缓存状态可能不同。发生错误可查看 `report.json`、`engine.log` 和 `av\service.log`。
