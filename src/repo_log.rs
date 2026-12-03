//! 仓库运行日志。每条事件一次追加，独立于快照事务和任务回执。
use anyhow::{Result, ensure};
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use std::{
    fmt,
    fs::File,
    io::Write,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub const FILE: &str = "service.log";

pub fn open(repo: &Path) -> Result<File> {
    let dir = Dir::open_ambient_dir(repo, ambient_authority())?;
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsSyncExt;
        use cap_std::fs::OpenOptionsExt;
        opts.mode(0o600).nonblock(true);
    }
    let file = dir.open_with(FILE, &opts)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "expected an ordinary unshared log file"
    );
    Ok(file.into_std())
}

pub fn record(repo: &Path, level: &str, message: fmt::Arguments<'_>) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let msg = message.to_string().replace(['\r', '\n', '\t'], " ");
    let line = format!(
        "{}.{:03} {level} pid={} {msg}\n",
        ts.as_secs(),
        ts.subsec_millis(),
        std::process::id()
    );
    if let Err(err) = open(repo).and_then(|mut f| Ok(f.write_all(line.as_bytes())?)) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "cannot append {}: {err:#}",
            repo.join(FILE).display()
        );
    }
}

pub fn operation(repo: &Path, name: &str, run: impl FnOnce() -> Result<()>) -> Result<()> {
    let started = Instant::now();
    record(repo, "INFO", format_args!("op={name} started"));
    let result = run();
    let ms = started.elapsed().as_millis();
    match &result {
        Ok(()) => record(repo, "INFO", format_args!("op={name} done elapsed_ms={ms}")),
        Err(e) => record(
            repo,
            "ERROR",
            format_args!("op={name} failed elapsed_ms={ms} {e:#}"),
        ),
    }
    result
}
