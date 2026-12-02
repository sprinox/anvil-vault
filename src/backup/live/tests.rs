use super::*;
use crate::backup::{Tracking, tracked};
use std::cell::Cell;

thread_local! { static HOT: Cell<usize> = const { Cell::new(0) }; static COLD: Cell<usize> = const { Cell::new(0) }; }
struct Fixture {
    io: LiveIo,
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    world: PathBuf,
    db: Connection,
}
impl Fixture {
    fn new() -> Result<Self> {
        HOT.set(0);
        COLD.set(0);
        HOOK.set(None);
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("r");
        let world = tmp.path().join("w");
        store::init(&repo)?;
        fs::create_dir(&world)?;
        fs::write(world.join("hot.dat"), b"AAAA")?;
        fs::write(world.join("cold.dat"), b"fixed")?;
        let db = store::open(&repo)?;
        Ok(Self {
            io: LiveIo::default(),
            _tmp: tmp,
            repo,
            world,
            db,
        })
    }
    fn run(&mut self) -> Result<i64> {
        self.run_with_warning(&|_| Ok(()))
    }
    fn run_with_warning(&mut self, warning: &dyn Fn(&str) -> Result<()>) -> Result<i64> {
        tracked(
            &mut self.db,
            &self.repo,
            &self.world,
            Options {
                strict: true,
                ..Options::default()
            },
            Tracking {
                io: Some(&self.io),
                on_source_warning: Some(warning),
                live_world: true,
                request: Some("test-job"),
                ..Tracking::default()
            },
            store::SnapshotMetadata::manual(),
        )
    }
    fn restored(&mut self, id: i64, name: &str) -> Result<Vec<u8>> {
        let out = self._tmp.path().join("out");
        crate::restore::run(&mut self.db, &self.repo, id, &out)?;
        Ok(fs::read(out.join(name))?)
    }
    fn warned(&mut self, path: &str) -> Result<i64> {
        let warnings = std::cell::RefCell::new(String::new());
        let id = self.run_with_warning(&|s| {
            warnings.borrow_mut().push_str(s);
            Ok(())
        })?;
        assert!(warnings.borrow().contains(path), "{}", warnings.borrow());
        Ok(id)
    }
    fn failed(&mut self, what: &str) -> Result<()> {
        let e = self.run().unwrap_err();
        assert!(format!("{e:#}").contains(what), "{e:#}");
        let counts: (i64, i64) = self.db.query_one(
            "SELECT (SELECT count(*) FROM snapshots),(SELECT count(*) FROM service_receipts)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(counts, (0, 0));
        assert_eq!(fs::read_dir(self.repo.join("packs"))?.count(), 0);
        crate::volume::check_catalog(&self.db)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        HOOK.set(None);
    }
}

#[test]
fn only_the_changed_file_retries_and_the_new_bytes_restore() -> Result<()> {
    let mut f = Fixture::new()?;
    // 常开的可写句柄强制 Windows 走实际服务器常见的共享读取路径。
    let _writer = fs::OpenOptions::new()
        .write(true)
        .open(f.world.join("hot.dat"))?;
    HOOK.set(Some(|point, p| {
        if point == Point::Copied {
            if p.ends_with("hot.dat") {
                HOT.set(HOT.get() + 1);
                if HOT.get() == 1 {
                    fs::write(p, b"BBBB").unwrap();
                    #[cfg(unix)]
                    File::options()
                        .write(true)
                        .open(p)
                        .unwrap()
                        .set_modified(std::time::UNIX_EPOCH)
                        .unwrap();
                }
            } else {
                COLD.set(COLD.get() + 1);
            }
        }
    }));
    let id = f.run()?;
    assert_eq!((HOT.get(), COLD.get()), (2, 1));
    assert_eq!(f.io.capture.get(), 13); // hot 4 字节两次，cold 5 字节一次。
    assert_eq!(f.io.retries.get(), 1);
    #[cfg(windows)]
    {
        assert_eq!(f.io.compare.get(), 8);
        assert_eq!(f.io.final_read.get(), 4);
        assert_eq!(f.io.discarded.get(), 8);
    }
    assert_eq!(f.restored(id, "hot.dat")?, b"BBBB");
    Ok(())
}
#[test]
fn omits_only_the_continuously_mutating_file() -> Result<()> {
    let mut f = Fixture::new()?;
    fs::write(f.repo.join(POLICY), "hot.dat\n")?;
    HOOK.set(Some(|point, p| {
        if point == Point::Copied && p.ends_with("hot.dat") {
            HOT.set(HOT.get() + 1);
            fs::write(p, vec![42; 4 + HOT.get()]).unwrap();
        }
    }));
    let id = f.warned("hot.dat")?;
    assert_eq!(HOT.get(), 3);
    assert_eq!(f.restored(id, "cold.dat")?, b"fixed");
    assert!(!f._tmp.path().join("out/hot.dat").exists());
    Ok(())
}
#[test]
fn ordinary_file_changed_after_capture_warns_and_restores_captured_bytes() -> Result<()> {
    let mut f = Fixture::new()?;
    let _writer = fs::OpenOptions::new()
        .write(true)
        .open(f.world.join("hot.dat"))?;
    HOOK.set(Some(|point, root| {
        if point == Point::BeforePublish {
            let path = root.join("hot.dat");
            fs::write(&path, b"BBBB").unwrap();
            #[cfg(unix)]
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
        }
    }));
    let id = f.warned("hot.dat")?;
    assert_eq!(f.restored(id, "hot.dat")?, b"AAAA");
    Ok(())
}
#[test]
fn independent_file_preserves_captured_bytes_after_a_late_write() -> Result<()> {
    let mut f = Fixture::new()?;
    fs::write(f.repo.join(POLICY), "# standalone mod telemetry\nhot.dat\n")?;
    let original = vec![0xaa; RAM_LIMIT as usize + 1];
    fs::write(f.world.join("hot.dat"), &original)?;
    HOOK.set(Some(|point, root| {
        if point == Point::BeforePublish {
            fs::write(root.join("hot.dat"), b"later").unwrap();
        }
    }));
    let id = f.warned("hot.dat")?;
    assert_eq!(f.restored(id, "hot.dat")?, original);
    assert_eq!(f.io.spool_read.get(), 2 * original.len() as u64);
    assert_eq!(f.io.spool_write.get(), original.len() as u64);
    Ok(())
}
#[test]
fn independent_file_replacement_and_disappearance_warn() -> Result<()> {
    for replace in [false, true] {
        let mut f = Fixture::new()?;
        fs::write(f.repo.join(POLICY), "hot.dat")?;
        HOT.set(usize::from(replace));
        HOOK.set(Some(|point, root| {
            if point == Point::BeforePublish {
                let path = root.join("hot.dat");
                fs::rename(&path, root.join("old")).unwrap();
                if HOT.get() == 1 {
                    fs::write(path, b"AAAA").unwrap();
                }
            }
        }));
        let id = f.warned("hot.dat")?;
        assert_eq!(f.restored(id, "hot.dat")?, b"AAAA");
    }
    Ok(())
}
#[test]
fn notices_new_directory_member_even_if_mtime_is_restored() -> Result<()> {
    let mut f = Fixture::new()?;
    HOOK.set(Some(|point, root| {
        if point == Point::BeforePublish {
            let old = fs::metadata(root).unwrap().modified().unwrap();
            fs::write(root.join("new.dat"), b"late").unwrap();
            #[cfg(unix)]
            File::open(root).unwrap().set_modified(old).unwrap();
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
                };
                File::options()
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(root)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
        }
    }));
    let id = f.warned("提交前源已变化")?;
    assert_eq!(f.restored(id, "hot.dat")?, b"AAAA");
    assert!(!f._tmp.path().join("out/new.dat").exists());
    Ok(())
}
#[test]
fn invalid_policy_is_fail_closed_and_offline_ignores_it() -> Result<()> {
    let mut f = Fixture::new()?;
    fs::write(f.repo.join(POLICY), "../other\n")?;
    f.failed(POLICY)?;
    let id = crate::backup::run(&mut f.db, &f.repo, &f.world, Options::default())?;
    assert_eq!(f.restored(id, "hot.dat")?, b"AAAA");
    Ok(())
}

#[test]
fn late_failure_preserves_committed_pack_bytes_and_snapshot() -> Result<()> {
    let mut f = Fixture::new()?;
    let id = crate::backup::run(&mut f.db, &f.repo, &f.world, Options::default())?;
    let pack = fs::read_dir(f.repo.join("packs"))?.next().unwrap()?.path();
    let original = fs::read(&pack)?;
    fs::write(f.world.join("hot.dat"), b"unpublished content")?;
    HOOK.set(Some(|point, root| {
        if point == Point::BeforePublish {
            fs::write(root.join("hot.dat"), b"changed again").unwrap();
        }
    }));
    assert!(
        f.run_with_warning(&|_| anyhow::bail!("cannot persist warning"))
            .is_err()
    );
    assert_eq!(fs::read(pack)?, original);
    assert_eq!(fs::read_dir(f.repo.join("packs"))?.count(), 1);
    crate::volume::check_catalog(&f.db)?;
    assert_eq!(f.restored(id, "hot.dat")?, b"AAAA");
    Ok(())
}

const STATS: &str = "players/stats/12345678-abcd-1234-aaaa-123456789abc.json";

#[test]
fn stats_policy_only_matches_vanilla_layouts_and_uuid_names() {
    assert!(player_stats(STATS));
    assert!(player_stats(STATS.strip_prefix("players/").unwrap()));
    for name in [
        STATS.replace("players", "mod"),
        STATS.replace("12345678-", "12345678_"),
        STATS.replace("abcd", "abgd"),
        STATS.replace("stats", "data"),
        format!("{STATS}.bak"),
    ] {
        assert!(!player_stats(&name), "{name}");
    }
}

#[test]
fn stable_stats_restore_captured_bytes_and_warn_only_if_changed() -> Result<()> {
    for change in [false, true] {
        let mut f = Fixture::new()?;
        fs::create_dir_all(f.world.join("players/stats"))?;
        fs::write(f.world.join(STATS), br#"{"stats":{"test":1}}"#)?;
        if change {
            HOOK.set(Some(|point, root| {
                if point == Point::BeforePublish {
                    fs::write(root.join(STATS), br#"{"stats":{"test":2}}"#).unwrap();
                }
            }));
        }
        let warnings = std::cell::RefCell::new(Vec::new());
        let id = f.run_with_warning(&|s| {
            warnings.borrow_mut().push(s.to_owned());
            Ok(())
        })?;
        assert_eq!(warnings.borrow().len(), usize::from(change));
        if change {
            assert!(warnings.borrow()[0].contains("12345678-abcd"));
        }
        assert_eq!(f.restored(id, STATS)?, br#"{"stats":{"test":1}}"#);
    }
    Ok(())
}

#[test]
fn late_write_to_incomplete_stats_or_replacement_warns() -> Result<()> {
    for replace in [false, true] {
        let mut f = Fixture::new()?;
        fs::create_dir_all(f.world.join("players/stats"))?;
        fs::write(f.world.join(STATS), if replace { "{}" } else { "{" })?;
        HOT.set(usize::from(replace));
        HOOK.set(Some(|point, root| {
            if point == Point::BeforePublish {
                let p = root.join(STATS);
                if HOT.get() > 0 {
                    fs::rename(&p, root.join("old-stats")).unwrap();
                }
                fs::write(p, "{\"later\":1}").unwrap();
            }
        }));
        let id = f.warned("12345678-abcd")?;
        assert_eq!(
            f.restored(id, STATS)?,
            if replace { "{}" } else { "{" }.as_bytes()
        );
    }
    Ok(())
}
