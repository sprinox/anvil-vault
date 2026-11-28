use super::*;

pub(super) fn checkpoint(point: &str) {
    if std::env::var("ANVIL_UNIT_KILL_POINT").as_deref() == Ok(point) {
        std::process::exit(86);
    }
}

#[test]
fn crash_child() -> Result<()> {
    let Some(dir) = std::env::var_os("ANVIL_UNIT_CHILD") else {
        return Ok(());
    };
    let dir = PathBuf::from(dir);
    command(
        "serve",
        &dir.join("repo"),
        &[
            dir.join("world").into_os_string(),
            "--allow-rollback".into(),
        ],
    )
}

#[test]
fn recover_at_publication_boundaries() -> Result<()> {
    for (op, point) in [
        ("backup", "before-job-result"),
        ("rollback 1", "after-protection"),
        ("rollback 1", "between-renames"),
        ("rollback 1", "before-job-result"),
    ] {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let world = tmp.path().join("world");
        fs::create_dir(&world)?;
        fs::write(world.join("level.dat"), b"saved")?;
        store::init(&repo)?;
        backup::run(&mut store::open(&repo)?, &repo, &world, Options::default())?;
        fs::write(world.join("level.dat"), b"newer")?;
        let q = queue::open(&repo, true)?;
        let inst = setting(&q, "instance")?;
        q.execute(
            "INSERT INTO jobs(req,op,state) VALUES('job',?,'queued')",
            [op],
        )?;
        q.execute("INSERT INTO world_jobs(req) VALUES('job')", [])?;
        let kill = || -> Result<()> {
            let proc = Command::new(std::env::current_exe()?)
                .args(["--exact", "daemon::tests::crash_child", "--nocapture"])
                .env("ANVIL_UNIT_CHILD", tmp.path())
                .env("ANVIL_UNIT_KILL_POINT", point)
                .output()?;
            ensure!(proc.status.code() == Some(86), "unexpected exit: {proc:?}");
            Ok(())
        };
        kill()?;
        if op == "backup" {
            reconcile(&q, &repo, &inst)?;
            assert_eq!(
                q.query_one("SELECT result FROM jobs WHERE state='done'", [], |r| r
                    .get::<_, String>(
                    0
                ))?,
                "2"
            );
        } else {
            let mut db = store::open(&repo)?;
            let guard = db.query_one(
                "SELECT result FROM service_receipts WHERE request=?",
                [format!("{inst}:job:protection")],
                |r| r.get::<_, String>(0),
            )?;
            assert_eq!(guard, "2");
            let guard_out = tmp.path().join("guard");
            restore::run(&mut db, &repo, 2, &guard_out)?;
            assert_eq!(fs::read(guard_out.join("level.dat"))?, b"newer");
            if point == "after-protection" {
                assert_eq!(fs::read(world.join("level.dat"))?, b"newer");
                assert_eq!(peer::fence(&q)?, None);
                kill()?; // Retry the identical request up to exactly the same publication boundary.
                q.execute(
                    "INSERT INTO jobs(req,op,state) VALUES('stop','stop','queued')",
                    [],
                )?;
                command(
                    "serve",
                    &repo,
                    &[world.clone().into_os_string(), "--allow-rollback".into()],
                )?;
                assert_eq!(
                    q.query_one(
                        "SELECT result FROM jobs WHERE req='job' AND state='done'",
                        [],
                        |r| r.get::<_, String>(0)
                    )?,
                    "target=1 protection=2"
                );
                assert_eq!(fs::read(world.join("level.dat"))?, b"saved");
            } else {
                assert_eq!(peer::fence(&q)?.as_deref(), Some("job"));
                assert!(command("serve", &repo, &[world.clone().into_os_string()]).is_err());
                let old = world.with_file_name(format!(".anvil-old-{inst}-job"));
                assert_eq!(fs::read(old.join("level.dat"))?, b"newer");
                if point == "between-renames" {
                    assert!(!world.exists());
                    assert!(resolve_locked(&repo, "job").is_err());
                    restore::rename_new(
                        &world.with_file_name(format!(".anvil-stage-{inst}-job")),
                        &world,
                    )?;
                }
                resolve_locked(&repo, "job")?;
                assert_eq!(
                    q.query_one("SELECT state FROM jobs WHERE req='job'", [], |r| r
                        .get::<_, String>(0))?,
                    "uncertain"
                );
            }
        }
        assert_eq!(maintenance::verify(&mut store::open(&repo)?)?.0, 2);
    }
    Ok(())
}

#[test]
fn legacy_authorizations_never_transfer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let legacy = Connection::open(tmp.path().join("service-v1.db"))?;
    legacy.execute_batch("CREATE TABLE jobs(state); CREATE TABLE settings(k); CREATE TABLE peer(sid); INSERT INTO jobs VALUES('waiting');")?;
    assert!(queue::check_legacy(tmp.path()).is_err());
    legacy.execute_batch("DELETE FROM jobs; INSERT INTO settings VALUES('rollback');")?;
    assert!(queue::check_legacy(tmp.path()).is_err());
    legacy.execute_batch("DELETE FROM settings; INSERT INTO peer VALUES('old');")?;
    assert!(queue::check_legacy(tmp.path()).is_err());
    legacy.execute_batch("DELETE FROM peer;")?;
    queue::check_legacy(tmp.path())
}

#[test]
fn sqlite_only_receipt_never_grants_success() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    store::init(&repo)?;
    let db = store::open(&repo)?;
    // 模拟 SQLite commit 成功但替换 CURRENT 之前失败，不能直接相信 DB 中的数字。
    store::receipt(&db, "instance:request", "1")?;
    let mut warning = None;
    let err = finish_mutation(
        &db,
        &repo,
        "instance:request",
        Err::<i64, _>(anyhow::anyhow!("interrupted publication")),
        &mut warning,
    )
    .unwrap_err();
    assert!(err.is::<Unconfirmed>() && warning.is_none());
    assert!(crate::volume::repair_mirror(&db).is_err());
    drop(db);
    crate::volume::rebuild(&repo)?;
    assert_eq!(
        read_receipt(&store::open(&repo)?, "instance:request")?,
        None
    );
    Ok(())
}
