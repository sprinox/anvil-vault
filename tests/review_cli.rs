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
#[test]
fn delete_leaves_a_mixed_pack_unchanged_until_compact() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let world = tmp.path().join("world");
    fs::create_dir(&world)?;
    let run = |op, args: &[&Path]| -> Result<String> {
        let p = cli(&[op], &repo, args)?;
        ensure!(p.status.success(), "{}", String::from_utf8_lossy(&p.stderr));
        Ok(String::from_utf8(p.stdout)?.trim().to_owned())
    };
    run("init", &[])?;
    fs::write(world.join("shared"), vec![42u8; 1 << 20])?;
    for value in [b"A", b"B"] {
        fs::write(world.join("small"), value)?;
        run("backup", &[&world])?;
    }
    let pack = fs::read_dir(repo.join("packs"))?.next().unwrap()?.path();
    let before = fs::read(&pack)?;
    run("delete", &[Path::new("1")])?;
    assert_eq!(before, fs::read(&pack)?);
    assert!(run("space", &[])?.starts_with("mixed_packs=1 "));
    run("rebuild-index", &[])?;
    run("compact", &[])?;
    assert!(!pack.exists());
    assert!(run("space", &[])?.contains("reclaimable_pack_bytes=0 "));
    run("verify", &[])?;
    let out = tmp.path().join("out");
    run("restore", &[Path::new("2"), &out])?;
    assert_eq!(
        fs::read(out.join("shared"))?,
        fs::read(world.join("shared"))?
    );
    assert_eq!(fs::read(out.join("small"))?, b"B");
    run("delete", &[Path::new("2")])?;
    assert_eq!(fs::read_dir(repo.join("packs"))?.count(), 0);
    Ok(())
}
