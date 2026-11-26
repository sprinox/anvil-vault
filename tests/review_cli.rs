use anyhow::{Result, ensure};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(args: &[&str], repo: &Path, tail: &[&Path]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_anvil-vault"))
        .args(args)
        .arg(repo)
        .args(tail)
        .output()?)
}

#[test]
fn conflicting_cli_exits_before_reading_source_and_os_releases_lock() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("vault");
    ensure!(cli(&["init"], &repo, &[])?.status.success());
    let reader = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(repo.join("vault.lock"))?;
    reader.lock_shared()?;
    let missing = tmp.path().join("missing");
    let attempt = cli(&["backup"], &repo, &[&missing])?;
    assert!(!attempt.status.success());
    assert!(String::from_utf8_lossy(&attempt.stderr).contains("repository busy"));
    assert!(cli(&["verify"], &repo, &[])?.status.success());
    drop(reader);
    fs::create_dir(&missing)?;
    let retry = cli(&["backup"], &repo, &[&missing, Path::new("--strict")])?;
    assert!(retry.status.success());
    assert_eq!(retry.stdout.trim_ascii(), b"1");
    Ok(())
}
