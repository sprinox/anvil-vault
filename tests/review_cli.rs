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
fn public_usage_omits_private_import_protocol() -> Result<()> {
    for args in [vec![], vec!["--help"], vec!["-h"], vec!["unknown-command"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_anvil-vault"))
            .args(args)
            .output()?;
        let usage = if out.status.success() {
            out.stdout
        } else {
            out.stderr
        };
        let usage = String::from_utf8(usage)?;
        assert!(usage.contains("anvil-vault backup"));
        for private in ["prime-import-db", "FINGERPRINT", "--mca-cache-mib"] {
            assert!(!usage.contains(private));
        }
    }
    Ok(())
}

#[test]
fn optional_repo_resolves_from_cwd_without_initializing_or_crossing_repos() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path();
    fs::create_dir(cwd.join("world"))?;
    fs::write(cwd.join("world/level.dat"), b"world bytes")?;
    let run = |args: &[&str], ok: bool| -> Result<String> {
        let p = Command::new(env!("CARGO_BIN_EXE_anvil-vault"))
            .current_dir(cwd)
            .args(args)
            .output()?;
        ensure!(
            p.status.success() == ok,
            "{args:?}: {}",
            String::from_utf8_lossy(&p.stderr)
        );
        Ok(String::from_utf8(p.stdout)?.trim().to_owned())
    };
    run(&["list"], false)?;
    assert!(!cwd.join("anvil-vault-repo").exists());
    run(&["init"], true)?;
    run(&["init"], false)?;
    run(&["init", "--repo", "jobs"], true)?;
    assert_eq!(
        run(&["backup", "world", "--note", "--repo", "--strict"], true)?,
        "1"
    );
    run(&["backup", "world", "--note"], false)?;
    run(
        &["start", "world", "--allow-rollback", "--no-rollback"],
        false,
    )?;
    assert_eq!(
        run(&["list"], true)?,
        run(&["list", "anvil-vault-repo"], true)?
    );
    assert!(run(&["snapshot-info", "1"], true)?.ends_with("manual\t2d2d7265706f"));
    assert!(run(&["list", "jobs"], true)?.is_empty());
    run(&["verify", "--memory-mib", "256"], true)?;
    run(&["restore", "1", "restored"], true)?;
    assert_eq!(fs::read(cwd.join("restored/level.dat"))?, b"world bytes");
    // 显式仓库即使与 ctl 子命令同名，也不能误查默认仓库。
    run(&["start", "--repo", "jobs", "world", "--no-rollback"], true)?;
    let info = run(&["ctl", "--repo", "jobs", "world-info"], true);
    run(&["ctl", "./jobs", "submit", "finish", "stop"], true)?;
    let done = run(&["ctl", "--repo", "jobs", "wait", "finish", "5000"], true)?;
    assert!(done.contains("\tdone\t"));
    assert!(info?.starts_with("AVP2\t"));
    let log = fs::read_to_string(cwd.join("jobs/service.log"))?;
    assert!(log.contains("op=serve ready") && log.contains("request=finish op=stop started"));
    run(&["delete", "--repo", "jobs", "1"], false)?;
    run(&["delete-range", "1", "1"], true)?;
    assert!(run(&["list"], true)?.is_empty());
    Ok(())
}

#[test]
fn conflicting_cli_exits_before_reading_source_and_os_releases_lock() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("vault");
    ensure!(cli(&["init"], &repo, &[])?.status.success());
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
    let attempt = cli(&["backup"], &repo, &[&missing])?;
    assert!(!attempt.status.success());
    assert!(String::from_utf8_lossy(&attempt.stderr).contains("repository busy"));
    assert!(cli(&["verify"], &repo, &[])?.status.success());
    drop(reader);
    fs::create_dir(&missing)?;
    let retry = cli(&["backup"], &repo, &[&missing, Path::new("--strict")])?;
    assert!(retry.status.success());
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
    let db = rusqlite::Connection::open(repo.join("vault.db"))?;
    let dead: usize = db.query_row("SELECT pos+70 FROM frames JOIN objects USING(id) WHERE kind=0 AND size=1 ORDER BY id LIMIT 1", [], |r| r.get(0))?;
    drop(db);
    run("delete", &[Path::new("1")])?;
    assert_eq!(before, fs::read(&pack)?);
    assert!(run("space", &[])?.starts_with("mixed_packs=1 "));
    run("scrub", &[])?;
    let mut damaged = before.clone();
    damaged[dead] ^= 1;
    fs::write(&pack, damaged)?;
    run("verify", &[])?; // 活对象未受影响。
    assert!(!cli(&["scrub"], &repo, &[])?.status.success());
    assert!(!cli(&["rebuild-index"], &repo, &[])?.status.success());
    fs::write(&pack, &before)?;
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

#[test]
fn retired_indexes_are_never_opened_or_upgraded() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let world = tmp.path().join("world");
    fs::create_dir(&world)?;
    for version in [1, 2, 3] {
        let repo = tmp.path().join(format!("v{version}"));
        fs::create_dir(&repo)?;
        let index = repo.join("vault.db");
        let db = rusqlite::Connection::open(&index)?;
        db.pragma_update(None, "application_id", 0x41564c54)?;
        db.pragma_update(None, "user_version", version)?;
        db.execute_batch("CREATE TABLE sentinel(value); INSERT INTO sentinel VALUES(42);")?;
        drop(db);
        let before = fs::read(&index)?;
        for (cmd, args) in [
            ("list", vec![]),
            ("backup", vec![world.as_path()]),
            ("verify", vec![]),
            ("compact", vec![]),
            ("rebuild-index", vec![]),
            ("init", vec![]),
            ("start", vec![world.as_path()]),
            ("serve", vec![world.as_path()]),
            ("ctl", vec![Path::new("health")]),
        ] {
            let out = cli(&[cmd], &repo, &args)?;
            assert!(
                !out.status.success(),
                "unexpected success: {cmd} on v{version}"
            );
            assert_eq!(
                fs::read_dir(&repo)?.count(),
                1,
                "{cmd} left files in v{version}"
            );
            assert_eq!(fs::read(&index)?, before);
        }
    }
    Ok(())
}

#[test]
fn current_catalog_cannot_overwrite_a_different_index_format() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("vault");
    assert!(cli(&["init"], &repo, &[])?.status.success());
    let index = repo.join("vault.db");
    let db = rusqlite::Connection::open(&index)?;
    db.pragma_update(None, "user_version", 2)?;
    drop(db);
    let before = fs::read(&index)?;
    let catalog = fs::read(repo.join("CURRENT.avc"))?;
    assert!(
        !cli(&["ctl"], &repo, &[Path::new("health")])?
            .status
            .success()
    );
    assert!(!repo.join("service.lock").try_exists()?);
    for cmd in ["list", "rebuild-index", "repair-mirror"] {
        assert!(!cli(&[cmd], &repo, &[])?.status.success(), "{cmd}");
        assert_eq!(fs::read(&index)?, before);
        assert_eq!(fs::read(repo.join("CURRENT.avc"))?, catalog);
    }
    Ok(())
}

#[test]
fn retired_service_state_is_not_read_or_taken_over() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let world = tmp.path().join("world");
    fs::create_dir(&world)?;
    for (marker, bytes) in [
        ("service-v1.db", b"".as_slice()),
        ("rollback.pending", b"do not discard"),
    ] {
        let repo = tmp.path().join(format!("with-{marker}"));
        assert!(cli(&["init"], &repo, &[])?.status.success());
        let log = fs::read(repo.join("service.log"))?;
        fs::write(repo.join(marker), bytes)?;
        for (cmd, arg) in [
            ("ctl", Path::new("health")),
            ("start", world.as_path()),
            ("serve", world.as_path()),
        ] {
            let out = cli(&[cmd], &repo, &[arg])?;
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains(marker));
            assert_eq!(fs::read(repo.join(marker))?, bytes);
            assert_eq!(fs::read(repo.join("service.log"))?, log);
            for name in ["vault.lock", "service-v2.db", "service.lock"] {
                assert!(!repo.join(name).try_exists()?, "{cmd} created {name}");
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn new_repo_and_packs_are_private_under_permissive_umask() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir()?;
    let repo = t.path().join("repo");
    let world = t.path().join("world");
    fs::create_dir(&world)?;
    fs::write(world.join("data"), b"secret")?;
    for cmd in [
        vec!["init".as_ref(), repo.as_path()],
        vec!["backup".as_ref(), &repo, &world],
    ] {
        let status = Command::new("sh")
            .args(["-c", "umask 0022; exec \"$@\"", "sh"])
            .arg(env!("CARGO_BIN_EXE_anvil-vault"))
            .args(cmd)
            .status()?;
        assert!(status.success());
    }
    let pack = repo.join("packs/0000000000000001.avp");
    assert_eq!(fs::metadata(&repo)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&pack)?.permissions().mode() & 0o777, 0o600);
    let out = t.path().join("out");
    assert!(
        cli(&["restore"], &repo, &[Path::new("1"), &out])?
            .status
            .success()
    );
    assert_eq!(fs::read(out.join("data"))?, b"secret");
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o750))?;
    let diagnostic = cli(&["space"], &repo, &[])?;
    assert!(String::from_utf8_lossy(&diagnostic.stderr).contains("0750"));
    assert_eq!(fs::metadata(&repo)?.permissions().mode() & 0o777, 0o750);
    Ok(())
}
