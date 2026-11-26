//! A watcher is a wake-up hint. Only matching NTFS file revisions across a continuous
//! journal may replace a content read, and only inside a cooperating paused-world window.
use crate::store::{self, Key};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{collections::HashMap, fs::File, path::Path};

#[cfg(windows)]
#[allow(unsafe_code)]
mod native;
#[cfg(not(windows))]
mod native {
    use std::{fs::File, path::Path};
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Revision;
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
pub use native::Changes;
use native::{Journal, Revision};

const LIMIT: usize = 16_384;
struct Entry {
    revision: Revision,
    key: Key,
    region: bool,
    seen: bool,
}
#[derive(Default)]
pub struct Tracker {
    files: HashMap<String, Entry>,
    base: Option<(i64, Key)>,
    journal: Option<Journal>,
    pub read_bytes: u64,
    pub reused_bytes: u64,
    pub reused_files: u64,
}
impl Tracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn begin(&mut self, db: &Connection, world: &Path) -> Result<()> {
        let latest: Option<i64> =
            db.query_one("SELECT max(id) FROM snapshots", [], |r| r.get(0))?;
        let next = Journal::at(world);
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
                },
            );
        }
    }
    pub fn validate(&mut self, world: &Path) -> Result<()> {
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
                "NTFS journal changed during cached backup; retry with backup-full"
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
            "ntfs-usn"
        } else {
            "full-read"
        }
    }
}
