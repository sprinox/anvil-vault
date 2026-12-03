//! 独立测试进程使 vault.lock 的最后一个句柄归本用例所有。
//! Unix 上同进程内其他并行测试 fork 时可能继承句柄，直到 exec 才关闭。
use anyhow::{Result, ensure};
use std::{fs, path::Path, process::Command};

#[test]
fn conflicting_cli_exits_before_reading_source_and_os_releases_lock() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("vault");
    let cli = |command: &str, args: &[&Path]| {
        Command::new(env!("CARGO_BIN_EXE_anvil-vault"))
            .arg(command)
            .arg(&repo)
            .args(args)
            .output()
    };
    let init = cli("init", &[])?;
    ensure!(
        init.status.success(),
        "init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let log = repo.join("service.log");
    let initial = fs::read_to_string(&log)?;
    assert!(initial.contains("op=init done"));
    let reader = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(repo.join("vault.lock"))?;
    reader.lock_shared()?;
    let missing = tmp.path().join("missing");
    let attempt = cli("backup", &[&missing])?;
    assert!(!attempt.status.success());
    assert!(String::from_utf8_lossy(&attempt.stderr).contains("repository busy"));
    let verify = cli("verify", &[])?;
    ensure!(
        verify.status.success(),
        "verify: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    drop(reader);
    fs::create_dir(&missing)?;
    let retry = cli("backup", &[&missing, Path::new("--strict")])?;
    ensure!(
        retry.status.success(),
        "backup after reader closed ({}): {}",
        retry.status,
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(retry.stdout.trim_ascii(), b"1");
    let appended = fs::read_to_string(log)?;
    let entries = appended
        .strip_prefix(&initial)
        .expect("init log was overwritten");
    assert!(
        entries
            .lines()
            .any(|l| l.contains("op=backup failed") && l.contains("repository busy"))
    );
    assert!(entries.contains("op=backup snapshot=1") && entries.contains("op=backup done"));
    Ok(())
}
