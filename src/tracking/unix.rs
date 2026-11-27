//! Advisory fingerprints and recursive invalidations, not a filesystem journal.
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode},
};
use rustix::fs::{Mode, OFlags, open};
use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Revision {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
impl Revision {
    fn of(m: &Metadata) -> Option<Self> {
        (m.is_file() && m.nlink() == 1).then(|| Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }
    pub fn matches_handle(self, file: &File) -> bool {
        file.metadata().ok().and_then(|m| Self::of(&m)) == Some(self)
    }
    pub fn matches(self, path: &Path) -> bool {
        fs::symlink_metadata(path).ok().and_then(|m| Self::of(&m)) == Some(self)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Journal(u64, u64);
impl Journal {
    pub fn at(world: &Path) -> Option<Self> {
        let m = fs::symlink_metadata(world).ok()?;
        m.is_dir().then(|| Self(m.dev(), m.ino()))
    }
    pub fn follows(self, old: Self) -> bool {
        self == old
    }
    pub fn probe(self, path: &Path) -> Option<(File, Revision)> {
        let f = File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .ok()?,
        );
        let rev = Revision::of(&f.metadata().ok()?)?;
        (self.0 == rev.dev).then_some((f, rev))
    }
}

#[derive(Default)]
pub struct Batch {
    pub lost: bool,
    paths: HashSet<PathBuf>,
    bytes: usize,
}
impl Batch {
    fn gap(&mut self) {
        self.lost = true;
        self.paths.clear();
        self.bytes = 0;
    }
    pub fn changed(&self) -> bool {
        self.lost || !self.paths.is_empty()
    }
    pub fn covers(&self, rel: &str) -> bool {
        self.lost || Path::new(rel).ancestors().any(|p| self.paths.contains(p))
    }
    fn record(&mut self, root: &Path, event: notify::Result<Event>) {
        if self.lost {
            return;
        }
        let Ok(event) = event else {
            self.gap();
            return;
        };
        if event.need_rescan() || matches!(event.kind, EventKind::Other | EventKind::Any) {
            self.gap();
            return;
        }
        if matches!(
            event.kind,
            EventKind::Access(
                AccessKind::Open(_) | AccessKind::Read | AccessKind::Close(AccessMode::Read)
            )
        ) {
            return;
        }
        if event.paths.is_empty() {
            self.gap();
            return;
        }
        for path in event.paths {
            let Ok(rel) = path.strip_prefix(root) else {
                self.gap();
                return;
            };
            if rel.as_os_str().is_empty() {
                self.gap();
                return;
            }
            if self.paths.insert(rel.to_owned()) {
                self.bytes += rel.as_os_str().len();
            }
            if self.paths.len() > 4096 || self.bytes > 256 * 1024 {
                self.gap();
                return;
            }
        }
    }
}
pub struct Changes {
    _watch: RecommendedWatcher,
    pending: Arc<Mutex<Batch>>,
    pub root: Journal,
}
impl Changes {
    pub fn open(world: &Path) -> Option<Self> {
        let root = Journal::at(world)?;
        let pending = Arc::new(Mutex::new(Batch::default()));
        let sink = pending.clone();
        let path = world.to_owned();
        let mut watch = RecommendedWatcher::new(
            move |e| {
                if let Ok(mut b) = sink.lock() {
                    b.record(&path, e);
                }
            },
            Config::default().with_follow_symlinks(false),
        )
        .ok()?;
        watch.watch(world, RecursiveMode::Recursive).ok()?;
        Some(Self {
            _watch: watch,
            pending,
            root,
        })
    }
    pub fn take(&self) -> Batch {
        self.pending
            .lock()
            .map(|mut b| std::mem::take(&mut *b))
            .unwrap_or_else(|_| Batch {
                lost: true,
                ..Batch::default()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{Flag, ModifyKind, RenameMode};

    #[test]
    fn rename_invalidates_both_subtrees_not_their_neighbors() {
        let root = Path::new("/world");
        let mut b = Batch::default();
        let move_event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(root.join("old"))
            .add_path(root.join("new"));
        b.record(root, Ok(move_event));
        assert!(b.covers("old/region/a") && b.covers("new/region/a"));
        assert!(!b.covers("older/region/a"));
        b.record(root, Ok(Event::new(EventKind::Any).set_flag(Flag::Rescan)));
        assert!(b.lost && b.covers("unrelated"));
    }

    #[test]
    fn read_access_is_not_a_write_and_event_backlog_is_bounded() {
        let root = Path::new("/world");
        let mut b = Batch::default();
        b.record(
            root,
            Ok(
                Event::new(EventKind::Access(AccessKind::Close(AccessMode::Read)))
                    .add_path(root.join("level.dat")),
            ),
        );
        assert!(!b.changed());
        for i in 0..4097 {
            b.record(
                root,
                Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join(i.to_string()))),
            );
        }
        assert!(b.lost && b.paths.is_empty());
    }

    #[test]
    fn fingerprints_reject_replacements_and_hard_links() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("file");
        fs::write(&path, b"first")?;
        let journal = Journal::at(tmp.path()).unwrap();
        let (held, first) = journal.probe(&path).unwrap();
        let stamp = held.metadata()?.modified()?;
        let replacement = tmp.path().join("other");
        fs::write(&replacement, b"other")?;
        File::options()
            .write(true)
            .open(&replacement)?
            .set_modified(stamp)?;
        fs::rename(&replacement, &path)?;
        assert!(!first.matches(&path));
        fs::hard_link(&path, tmp.path().join("alias"))?;
        assert!(journal.probe(&path).is_none());
        Ok(())
    }
}
