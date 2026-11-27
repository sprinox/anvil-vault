//! NTFS uses its journal. Unix heuristics are opt-in and only valid for a cooperating, quiescent world.
use crate::store::{self, Key};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{collections::HashMap, fs::File, path::Path};

#[cfg(windows)]
#[allow(unsafe_code)]
mod native;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "tracking/unix.rs"]
mod native;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod native {
    use std::{fs::File, path::Path};
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Revision;
    impl Revision {
        pub fn matches_handle(self, _: &File) -> bool {
            false
        }
    }
    #[derive(Clone, Copy)]
    pub struct Journal;
    impl Journal {
        pub fn at(_: &Path) -> Option<Self> {
            None
        }
        pub fn follows(self, _: Self) -> bool {
            false
        }
        pub fn probe(self, _: &Path) -> Option<(File, Revision)> {
            None
        }
    }
    pub struct Changes;
    impl Changes {
        pub fn open(_: &Path) -> Option<Self> {
            None
        }
        pub fn poll(&self) -> std::io::Result<bool> {
            Ok(false)
        }
    }
}
use native::{Changes, Journal, Revision};

const LIMIT: usize = 16_384;
struct Entry {
    revision: Revision,
    key: Key,
    region: bool,
    seen: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    reused: bool,
}
#[derive(Default)]
pub struct Tracker {
    files: HashMap<String, Entry>,
    base: Option<(i64, Key)>,
    journal: Option<Journal>,
    changes: Option<Changes>,
    pub batches: u64,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    policy: crate::codec::UnixTracking,
    pub read_bytes: u64,
    pub reused_bytes: u64,
    pub reused_files: u64,
}
impl Tracker {
    pub fn open(world: &Path) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let _ = world;
            Self::default()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Self {
                changes: Changes::open(world),
                ..Self::default()
            }
        }
    }
    pub fn listening(&self) -> bool {
        self.changes.is_some()
    }
    // Return true only when an entry reused by the current backup has been invalidated.
    pub fn poll(&mut self) -> bool {
        let Some(ch) = &self.changes else {
            return false;
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let batch = ch.take();
            if !batch.changed() {
                return false;
            }
            self.batches = self.batches.saturating_add(1);
            let mut hit = false;
            self.files.retain(|rel, entry| {
                let dirty = batch.covers(rel);
                hit |= dirty && entry.reused;
                !dirty
            });
            if batch.lost {
                self.changes = None;
                self.journal = None;
                self.base = None;
            }
            hit
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            match ch.poll() {
                Ok(true) => self.batches = self.batches.saturating_add(1),
                Ok(false) => (),
                Err(_) => self.changes = None,
            }
            false
        }
    }
    pub fn reset(&mut self) {
        self.files.clear();
        self.base = None;
        self.journal = None;
        self.read_bytes = 0;
        self.reused_bytes = 0;
        self.reused_files = 0;
    }
    pub fn begin(
        &mut self,
        db: &Connection,
        world: &Path,
        cfg: crate::codec::Options,
    ) -> Result<()> {
        self.poll();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let enabled = {
            use crate::codec::UnixTracking::*;
            if self.policy != cfg.unix_tracking {
                self.reset();
                self.changes = None;
                self.policy = cfg.unix_tracking;
            }
            if cfg.strict {
                self.reset();
            }
            match self.policy {
                Full => false,
                Mtime => true,
                Watch => {
                    if self
                        .changes
                        .as_ref()
                        .is_none_or(|w| Some(w.root) != Journal::at(world))
                    {
                        self.reset();
                        self.changes = Changes::open(world);
                    }
                    self.changes.is_some()
                }
            }
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let enabled = {
            let _ = cfg;
            true
        };
        let latest: Option<i64> =
            db.query_one("SELECT max(id) FROM snapshots", [], |r| r.get(0))?;
        let next = if enabled { Journal::at(world) } else { None };
        let same_snapshot = match self.base {
            Some((id, root)) if latest == Some(id) => store::snapshot(db, id)? == root,
            _ => false,
        };
        if !same_snapshot || !self.journal.zip(next).is_some_and(|(a, b)| b.follows(a)) {
            self.files.clear();
        }
        self.journal = next;
        for e in self.files.values_mut() {
            e.seen = false;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                e.reused = false;
            }
        }
        self.read_bytes = 0;
        self.reused_bytes = 0;
        self.reused_files = 0;
        Ok(())
    }
    pub fn probe(&self, path: &Path) -> Option<(File, Revision)> {
        self.journal?.probe(path)
    }
    pub fn hit(
        &mut self,
        rel: &str,
        rev: Option<Revision>,
        size: u64,
        region: bool,
    ) -> Option<Key> {
        if let Some(e) = self.files.get_mut(rel)
            && e.region == region
            && Some(e.revision) == rev
        {
            e.seen = true;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                e.reused = true;
            }
            self.reused_files += 1;
            self.reused_bytes += size;
            return Some(e.key);
        }
        self.files.remove(rel);
        self.read_bytes += size;
        None
    }
    pub fn remember(&mut self, rel: String, rev: Option<Revision>, key: Key, region: bool) {
        if let Some(revision) = rev
            && self.files.len() < LIMIT
        {
            self.files.insert(
                rel,
                Entry {
                    revision,
                    key,
                    region,
                    seen: true,
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    reused: false,
                },
            );
        }
    }
    pub fn validate(&mut self, world: &Path) -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            ensure!(
                !self.poll(),
                "cached source invalidated during backup; retry with backup-full"
            );
            for (rel, e) in &self.files {
                if e.seen {
                    ensure!(
                        e.revision.matches(&world.join(rel)),
                        "source changed during backup: {rel}"
                    );
                }
            }
        }
        self.files.retain(|_, e| e.seen);
        if self.journal.is_some()
            && !self
                .journal
                .zip(Journal::at(world))
                .is_some_and(|(a, b)| b.follows(a))
        {
            self.files.clear();
            self.journal = None;
            ensure!(
                self.reused_files == 0,
                "tracking baseline changed during cached backup; retry with backup-full"
            );
        }
        Ok(())
    }
    pub fn committed(&mut self, id: i64, root: Key) {
        self.base = Some((id, root));
    }
    pub fn live(&self) -> usize {
        self.files.len()
    }
    pub fn mode(&self) -> &'static str {
        if self.journal.is_some() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                if self.changes.is_some() {
                    "unix-watch+mtime"
                } else {
                    "unix-mtime"
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                "ntfs-usn"
            }
        } else {
            "full-read"
        }
    }
}
