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
    let mut args = vec![
        dir.join("world").into_os_string(),
        "--allow-rollback".into(),
    ];
    if dir.join("nether").exists() {
        args.extend(["--world".into(), dir.join("nether").into_os_string()]);
    }
    command("serve", &dir.join("repo"), &args)
}

#[test]
fn interrupted_group_switch_keeps_worlds_fenced() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let repo = root.join("repo");
    store::init(&repo)?;
    let world = root.join("world");
    let extra = root.join("nether");
    for dir in [&world, &extra] {
        fs::create_dir(dir)?;
        fs::write(dir.join("level.dat"), b"original")?;
    }
    backup::tracked(
        &mut store::open(&repo)?,
        &repo,
        &world,
        Options::default(),
        backup::Tracking {
            extra_worlds: std::slice::from_ref(&extra),
            ..Default::default()
        },
        store::SnapshotMetadata::manual(),
    )?;
    for dir in [&world, &extra] {
        fs::write(dir.join("level.dat"), b"current")?;
    }
    let q = queue::open(&repo, true)?;
    q.execute(
        "INSERT INTO jobs(req,op,state) VALUES('job','rollback 1','queued')",
        [],
    )?;
    q.execute("INSERT INTO world_jobs(req) VALUES('job')", [])?;
    let proc = Command::new(std::env::current_exe()?)
        .args(["--exact", "daemon::tests::crash_child"])
        .env("ANVIL_UNIT_CHILD", &root)
        .env("ANVIL_UNIT_KILL_POINT", "after-world-switch")
        .output()?;
    assert_eq!(proc.status.code(), Some(86));
    assert_eq!(fs::read(world.join("level.dat"))?, b"original");
    assert_eq!(fs::read(extra.join("level.dat"))?, b"current");
    assert_eq!(peer::fence(&q)?.as_deref(), Some("job"));
    assert!(
        command(
            "serve",
            &repo,
            &[setting(&q, "instance")?.into(), "--resume".into()]
        )
        .is_err()
    );
    let guard = root.join("guard");
    restore::run(&mut store::open(&repo)?, &repo, 2, &guard)?;
    for name in ["world", "nether"] {
        assert_eq!(fs::read(guard.join(name).join("level.dat"))?, b"current");
    }
    Ok(())
}

#[test]
fn recover_at_publication_boundaries() -> Result<()> {
    for (op, point) in [
        ("backup", "before-job-result"),
        ("rollback 1", "after-protection"),
        ("rollback 1", "between-renames"),
        ("rollback 1", "during-inplace"),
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
        if point == "during-inplace" {
            fs::write(repo.join("vault.conf"), "rollback_mode=in-place")?;
        }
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
                if point == "during-inplace" {
                    assert!(!old.exists());
                    assert_eq!(fs::read(world.join("level.dat"))?, b"saved");
                } else {
                    assert_eq!(fs::read(old.join("level.dat"))?, b"newer");
                }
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
fn incomplete_queue_is_not_upgraded() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = queue::open(tmp.path(), true)?;
    db.execute("DROP TABLE job_warnings", [])?;
    drop(db);
    let path = tmp.path().join(queue::DB);
    let before = fs::read(&path)?;
    assert!(queue::open(tmp.path(), true).is_err());
    assert_eq!(fs::read(path)?, before);
    Ok(())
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

#[test]
fn recorded_source_warning_survives_reopen_and_is_visible_with_done() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let q = queue::open(tmp.path(), true)?;
    let inst = setting(&q, "instance")?;
    q.execute(
        "INSERT INTO jobs(req,op,state) VALUES('job','backup','running')",
        [],
    )?;
    warn(tmp.path(), &q, "job", "captured stats")?;
    drop(q);
    let mut q = queue::open(tmp.path(), false)?;
    let get = |q: &mut Connection| -> Result<String> {
        let mut out = Vec::new();
        peer::control(
            &mut out,
            q,
            tmp.path(),
            &["world-warning", &inst, "job"],
            true,
            &Changes::default(),
        )?;
        Ok(String::from_utf8(out)?)
    };
    assert!(get(&mut q)?.ends_with("\tinfo\t\n"));
    let tx = q.transaction()?;
    warn(tmp.path(), &tx, "job", "mirror needs repair")?;
    queue::finish(&tx, "job", "done", "7")?;
    tx.commit()?;
    let log = std::fs::read_to_string(tmp.path().join(repo_log::FILE))?;
    assert!(
        log.contains("request=job captured stats")
            && log.contains("request=job mirror needs repair")
    );
    assert!(get(&mut q)?.ends_with("\tcaptured stats%0Amirror needs repair\n"));
    Ok(())
}

#[test]
fn notification_between_query_and_sleep_is_remembered() {
    let changes = Changes::default();
    let observed = changes.generation();
    // 通知先于真正等待到达时仍必须立刻重新读持久回执。
    changes.notify();
    let start = std::time::Instant::now();
    changes.wait(observed, Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(2));
}
