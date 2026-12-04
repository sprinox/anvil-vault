mod live;
mod offline;
pub(crate) use live::LiveIo;
pub(crate) use offline::Source as OfflineSource;
mod version;
use crate::{
    codec::{BLOCK, Frame, Options},
    store::{self, Key},
    tree::{self, Builder, DATA, DIR, FILE},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    fs::{self, Metadata},
    io::{ErrorKind, Read},
    path::Path,
    time::UNIX_EPOCH,
};

pub(crate) fn metadata(path: &Path) -> Result<Metadata> {
    let m = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            m.file_attributes() & 0x400 == 0,
            "reparse point: {}",
            path.display()
        );
    }
    ensure!(
        m.is_file() || m.is_dir(),
        "special file: {}",
        path.display()
    );
    Ok(m)
}
fn stamp(m: &Metadata) -> Result<i64> {
    let time = m.modified()?;
    let ns = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos())?,
        Err(e) => -i128::try_from(e.duration().as_nanos())?,
    };
    Ok(ns.try_into()?)
}
fn scan_live(
    db: &Connection,
    root: &Path,
    warnings: &mut live::Warnings,
    root_depth: usize,
) -> Result<u64> {
    let mut size = 0u64;
    let mut rel = std::path::PathBuf::new();
    let mut dirs: Vec<(i64, fs::ReadDir)> = Vec::new();
    let mut insert =
        db.prepare_cached("INSERT INTO scan(parent,name,rel,dir,size,mtime) VALUES(?,?,?,?,?,?)")?;
    loop {
        let (parent, name) = if let Some((id, entries)) = dirs.last_mut() {
            let Some(entry) = entries.next() else {
                dirs.pop();
                rel.pop();
                if dirs.is_empty() {
                    break;
                }
                continue;
            };
            let name = match entry {
                Ok(entry) => entry.file_name(),
                Err(e) => {
                    warnings.add(&root.join(&rel), format!("目录项读取失败，跳过该项（{e}）"));
                    continue;
                }
            };
            let Ok(name) = name.into_string() else {
                warnings.add(&root.join(&rel), "跳过非 UTF-8 名称");
                continue;
            };
            if rel.as_os_str().is_empty() && name == "session.lock" {
                continue;
            }
            tree::valid_name(&name)?;
            rel.push(&name);
            (*id, name)
        } else {
            (0, String::new())
        };
        let path = root.join(&rel);
        let entry = (|| -> Result<_> {
            let m = metadata(&path)?;
            let entries = if m.is_dir() {
                Some(fs::read_dir(&path)?)
            } else {
                None
            };
            Ok((stamp(&m)?, m, entries))
        })();
        let (mtime, m, entries) = match entry {
            Ok(entry) => entry,
            Err(e) if parent != 0 => {
                warnings.add(&path, format!("未收录（{e:#}）"));
                rel.pop();
                continue;
            }
            Err(e) => return Err(e),
        };
        if m.is_dir() {
            tree::check_dir_depth(root_depth + dirs.len())?;
        }
        insert.execute(params![
            parent,
            name,
            rel.to_str(),
            m.is_dir(),
            m.len(),
            mtime
        ])?;
        if let Some(entries) = entries {
            dirs.push((db.last_insert_rowid(), entries));
        } else {
            size = size.checked_add(m.len()).context("source too large")?;
            rel.pop();
            if dirs.is_empty() {
                break;
            }
        }
    }
    Ok(size)
}
pub(crate) fn blocks(
    db: &Connection,
    mut src: impl Read,
    path: &Path,
    rel: &str,
    size: u64,
    pending: &mut RegionQueue<'_, '_>,
) -> Result<Key> {
    pending.flush_due(db)?;
    let cfg = pending.block_options();
    let is_mca = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mca"));
    let mut remaining = size;
    let mut pages = Builder::new(FILE, cfg);
    let mut lone = None;
    let mut hints_ready = false;
    let mut pos = 0u64;
    loop {
        let mut batch = Vec::new();
        for _ in 0..cfg.workers {
            let n = remaining.min(BLOCK as u64) as usize;
            let mut raw = vec![0; n];
            let timing = crate::metrics::time(&crate::metrics::SOURCE_READ_HASH_US);
            src.read_exact(&mut raw)?;
            remaining -= n as u64;
            let key = store::digest(DATA, &raw);
            drop(timing);
            let new = !store::exists(db, &key)?;
            let base = if new && is_mca && cfg.mode != crate::codec::CompressionMode::Store {
                if !hints_ready {
                    db.execute("DELETE FROM prior", [])?;
                    let prev: Option<Key> = db
                        .prepare_cached(
                            "SELECT root FROM hints JOIN objects ON key=root WHERE path=?1 || ?2",
                        )?
                        .query_row([pending.hint_prefix, rel], |r| r.get(0))
                        .optional()?;
                    if let Some(old) = prev {
                        tree::hint_blocks(db, old, 0, &mut 0)?;
                    }
                    hints_ready = true;
                }
                let old: Option<Key> = db
                    .prepare_cached("SELECT key FROM prior WHERE pos=?")?
                    .query_row([pos], |r| r.get(0))
                    .optional()?;
                old.map(|old| store::anchor(db, &old))
                    .transpose()?
                    .flatten()
            } else {
                None
            };
            pos += 1;
            batch.push((key, new, raw, base));
            if remaining == 0 {
                break;
            }
        }
        let mut ready = Vec::with_capacity(batch.len());
        std::thread::scope(|scope| -> Result<()> {
            let mut workers = Vec::new();
            let parallel = batch.len() > 1;
            for (key, new, raw, base) in batch {
                let n = raw.len();
                let task = move || Frame::encode_with_base(&raw, is_mca, cfg, base);
                let (done, job) = if !new {
                    (None, None)
                } else if parallel {
                    (None, Some(scope.spawn(task)))
                } else {
                    (Some(task()?), None)
                };
                workers.push((key, n, done, job));
            }
            for (key, n, done, job) in workers {
                let frame = if let Some(w) = job {
                    Some(
                        w.join()
                            .map_err(|_| anyhow::anyhow!("encoder thread stopped"))??,
                    )
                } else {
                    done
                };
                ready.push((key, n, frame));
            }
            Ok(())
        })?;
        for (key, n, frame) in ready {
            if let Some(f) = frame {
                store::insert(db, key, DATA, n, f)?;
            }
            if size <= BLOCK as u64 {
                lone = Some(key);
            } else {
                pages.push(db, None, key)?;
            }
        }
        if remaining == 0 {
            break;
        }
    }
    let mut extra = [0];
    ensure!(src.read(&mut extra)? == 0, "source changed during backup");
    if let Some(key) = lone {
        Ok(key)
    } else {
        pages.finish(db)
    }
}
struct RegionJob {
    key: Key,
    raw: Vec<u8>,
    base: Option<(Key, store::DecodeJob)>,
}

impl RegionJob {
    fn encode(
        self,
        cfg: Options,
        parents: Option<&store::RegionParents>,
        source: Option<&dyn store::ParentSource>,
    ) -> Result<Frame> {
        let Self { key, raw, base } = self;
        if let Some(cache) = parents {
            return cache.encode_region(key, raw, base, cfg, source);
        }
        let base = base
            .map(|(k, job)| {
                let _t = crate::metrics::time(&crate::metrics::PARENT_DECODE_US);
                job.decode().map(|(_, b, _)| (k, b))
            })
            .transpose()?;
        Frame::region(&raw, cfg, base.as_ref().map(|(k, b)| (*k, b.as_slice())))
    }
}

// 每个编码器同时只接收一个区域。
type Encoder = std::sync::mpsc::Sender<(RegionJob, usize)>;
// 工作线程交还结果后即可复用，SQLite 和分卷始终由协调线程按 running 顺序写入。
enum RegionState {
    Encoding(Encoder),
    Ready(Frame),
}
const EXTRA_FRAMES: usize = 2;
const SMALL_FRAME_BYTES: usize = 2 << 20;

pub(crate) struct RegionQueue<'s, 'env> {
    hint_prefix: &'s str,
    scope: &'s std::thread::Scope<'s, 'env>,
    cfg: Options,
    parents: Option<&'s store::RegionParents>,
    source: Option<&'s dyn store::ParentSource>,
    // 可运行的线程数与普通文件可见的批次边界分别记录，扩容只影响前者。
    batch_size: usize,
    burst_budget: Option<crate::resources::WorkerBudget>,
    observed_regions: usize,
    tried_pair: bool,
    observed_bytes: usize,
    staged: Option<RegionJob>,
    running: std::collections::VecDeque<(Key, usize, RegionState)>,
    completions: std::sync::mpsc::Receiver<(Key, Result<Frame>)>,
    sender: std::sync::mpsc::Sender<(Key, Result<Frame>)>,
    idle: Vec<Encoder>,
    // 已到原批次落盘边界、尚未写完的前缀。普通文件写入前必须排空这部分，
    // 否则相同 DATA 键可能被另一种编码抢先写入，改变压缩率或分卷顺序。
    due: usize,
}

impl<'s, 'env> RegionQueue<'s, 'env> {
    pub(crate) fn new(
        scope: &'s std::thread::Scope<'s, 'env>,
        cfg: Options,
        parents: Option<&'s store::RegionParents>,
        source: Option<&'s dyn store::ParentSource>,
    ) -> Self {
        let (sender, completions) = std::sync::mpsc::channel();
        Self {
            hint_prefix: "",
            sender,
            completions,
            scope,
            cfg,
            parents,
            source,
            batch_size: cfg.region_workers,
            burst_budget: None,
            observed_regions: 0,
            tried_pair: false,
            observed_bytes: 0,
            staged: None,
            running: Default::default(),
            idle: Vec::new(),
            due: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.running.len() + usize::from(self.staged.is_some())
    }

    #[cfg(test)]
    pub(crate) fn assert_bounded(&self) {
        let slots = self.cfg.region_workers;
        let active = self
            .running
            .iter()
            .filter(|(_, _, state)| matches!(state, RegionState::Encoding(_)))
            .count();
        assert!(active + self.idle.len() <= slots);
        // make_room 后必须能以原有线程数接收下一份输入。
        assert!(active < slots);
        assert!(self.len() < slots || self.can_look_ahead());
    }

    // Encoding 的输入和工作区按整槽计费，已完成帧、尚未交付的输入按缓冲容量计费。
    // 只认协调线程收过的完成消息，尚在通道里的结果仍占整槽。
    fn occupied_slots(&self, slot_mib: usize) -> usize {
        let (_, region_mib) = self.cfg.encoder_slots_mib();
        let mut retained = self.staged.as_ref().map_or(0, |job| {
            job.raw.capacity() + job.base.as_ref().map_or(0, |(_, base)| base.buffer_bytes())
        });
        for (_, _, state) in &self.running {
            retained += match state {
                RegionState::Encoding(_) => region_mib << 20,
                RegionState::Ready(frame) => frame.bytes.capacity(),
            };
        }
        retained.div_ceil(slot_mib << 20)
    }

    fn block_options(&self) -> Options {
        let (block, _) = self.cfg.encoder_slots_mib();
        Options {
            workers: self
                .cfg
                .workers
                .saturating_sub(self.occupied_slots(block))
                .max(1),
            ..self.cfg
        }
    }

    fn contains(&self, key: &Key) -> bool {
        self.staged.as_ref().is_some_and(|j| j.key == *key)
            || self.running.iter().any(|(k, ..)| k == key)
    }

    pub(crate) fn widen_region_window(&mut self, slots: usize) {
        debug_assert!(slots >= self.cfg.region_workers);
        self.cfg.region_workers = slots;
        self.cfg.recipe_workers = slots;
    }

    fn observe_region(&mut self, bytes: usize) {
        // 到这里已经排除了未改文件、重复键和布局损坏的 MCA。
        let Some(mut budget) = self.burst_budget else {
            return;
        };
        self.observed_regions += 1;
        self.observed_bytes = self.observed_bytes.saturating_add(bytes);
        // 两个大区域已值得交叠编码。多区域阶段再按当时的可用内存申请其余名额。
        let slots = if self.observed_regions >= crate::resources::AUTO_REGION_SLOTS
            && self.observed_bytes >= 16 << 20
        {
            self.burst_budget = None;
            crate::resources::AUTO_REGION_SLOTS
        } else if !self.tried_pair
            && self.cfg.region_workers == 1
            && self.observed_regions >= 2
            && self.observed_bytes >= 8 << 20
        {
            self.tried_pair = true;
            2
        } else {
            return;
        };
        let Some(free) = crate::resources::available_mib() else {
            return;
        };
        let cache = budget.cache_bytes;
        budget.tune_region_budget(self.cfg.encoder_slots_mib().1, slots, free);
        let slots = budget.encoding_options(self.cfg).region_workers;
        // 已分配的父缓存继续计入预算。
        if budget.cache_bytes == cache && slots > self.cfg.region_workers {
            self.widen_region_window(slots);
            if crate::metrics::enabled() {
                eprintln!(
                    "burst_region_workers={slots} burst_memory_mib={}",
                    budget.memory_mib.unwrap_or(0)
                );
            }
        }
    }

    fn push(&mut self, job: RegionJob) -> Result<()> {
        self.observe_region(job.raw.len());
        if let Some(prev) = self.staged.replace(job) {
            self.start(prev, 1)?;
        }
        // 只按新到的非重复区域计数；跨过整批边界时，整批才应对普通文件可见。
        if self.len() - self.due == self.batch_size {
            self.due = self.len();
        }
        Ok(())
    }

    fn encoder(&self) -> Result<Encoder> {
        let (jobs, recv) = std::sync::mpsc::channel::<(RegionJob, usize)>();
        let send = self.sender.clone();
        let (parents, source, cfg) = (self.parents, self.source, self.cfg);
        std::thread::Builder::new().spawn_scoped(self.scope, move || {
            for (job, lanes) in recv {
                let cfg = Options {
                    recipe_workers: lanes,
                    ..cfg
                };
                let key = job.key;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    job.encode(cfg, parents, source)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("region encoder panicked")));
                let failed = result.is_err();
                if send.send((key, result)).is_err() || failed {
                    break;
                }
            }
        })?;
        Ok(jobs)
    }

    fn start(&mut self, job: RegionJob, lanes: usize) -> Result<()> {
        let worker = match self.idle.pop() {
            Some(w) => w,
            None => self.encoder()?,
        };
        let (key, n) = (job.key, job.raw.len());
        worker
            .send((job, lanes))
            .map_err(|_| anyhow::anyhow!("region encoder stopped"))?;
        self.running
            .push_back((key, n, RegionState::Encoding(worker)));
        Ok(())
    }

    fn receive(&mut self, full: bool) -> Result<()> {
        let timed = full && crate::metrics::enabled();
        let behind = timed
            && self
                .running
                .iter()
                .skip(1)
                .any(|(_, _, s)| matches!(s, RegionState::Ready(_)));
        let wait = crate::metrics::time(&crate::metrics::REGION_WAIT_US);
        let full_wait = timed.then(|| crate::metrics::time(&crate::metrics::REGION_FULL_WAIT_US));
        let head_wait =
            behind.then(|| crate::metrics::time(&crate::metrics::REGION_HEAD_BLOCKED_US));
        let (key, result) = self.completions.recv().context("region encoder stopped")?;
        drop((wait, full_wait, head_wait));
        let (_, _, state) = self
            .running
            .iter_mut()
            .find(|(k, ..)| *k == key)
            .context("unexpected region completion")?;
        let RegionState::Encoding(worker) = std::mem::replace(state, RegionState::Ready(result?))
        else {
            anyhow::bail!("duplicate region completion")
        };
        self.idle.push(worker);
        Ok(())
    }

    fn write_ready_front(&mut self, db: &Connection) -> Result<bool> {
        if !matches!(self.running.front(), Some((_, _, RegionState::Ready(_)))) {
            return Ok(false);
        }
        let Some((key, n, RegionState::Ready(frame))) = self.running.pop_front() else {
            unreachable!()
        };
        store::insert(db, key, DATA, n, frame)?;
        self.due = self.due.saturating_sub(1);
        Ok(true)
    }

    fn write_front(&mut self, db: &Connection) -> Result<()> {
        while !self.write_ready_front(db)? {
            ensure!(!self.running.is_empty(), "missing pending region");
            self.receive(false)?;
        }
        Ok(())
    }

    fn can_look_ahead(&self) -> bool {
        let slots = self.cfg.region_workers;
        let extra = self.running.len() - slots;
        slots > 1 && extra < EXTRA_FRAMES && self.running.iter().filter(|(_, _, state)| {
            matches!(state, RegionState::Ready(frame) if frame.bytes.capacity() <= SMALL_FRAME_BYTES)
        }).nth(extra).is_some()
    }

    pub(crate) fn make_room(&mut self, db: &Connection) -> Result<()> {
        let slots = self.cfg.region_workers;
        if self.len() >= slots
            && let Some(job) = self.staged.take()
        {
            self.start(job, 1)?;
            while self.running.len() >= slots {
                if self.write_ready_front(db)? {
                    continue;
                }
                // 仅用已经完成的小帧换取预读名额。额外保留至多两帧、4 MiB 容量，
                // 下一项使用已归还的线程，单槽配置仍逐帧落盘。
                if self.can_look_ahead() {
                    crate::metrics::add(&crate::metrics::REGION_LOOKAHEADS, 1);
                    break;
                }
                self.receive(true)?;
            }
        }
        Ok(())
    }

    fn flush_due(&mut self, db: &Connection) -> Result<()> {
        if self.due == self.len()
            && let Some(job) = self.staged.take()
        {
            self.start(job, 1)?;
        }
        while self.due > 0 {
            self.write_front(db)?;
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self, db: &Connection) -> Result<()> {
        if let Some(job) = self.staged.take() {
            let lanes = self
                .cfg
                .recipe_workers
                .saturating_sub(self.occupied_slots(self.cfg.encoder_slots_mib().1))
                .max(1);
            self.start(job, lanes)?;
        }
        while !self.running.is_empty() {
            self.write_front(db)?;
        }
        Ok(())
    }
}

#[test]
fn ready_frames_share_memory_budget_without_reserving_encoder_threads() {
    std::thread::scope(|scope| {
        let cfg = Options {
            workers: 12,
            region_workers: 3,
            ..Options::default()
        };
        let mut q = RegionQueue::new(scope, cfg, None, None);
        let (worker, _rx) = std::sync::mpsc::channel();
        q.running
            .push_back(([0; 32], 1, RegionState::Encoding(worker)));
        for n in 1..=2 {
            q.running.push_back((
                [n; 32],
                1,
                RegionState::Ready(Frame {
                    bytes: vec![0; 32],
                    tag: 13,
                    inner: 32,
                }),
            ));
        }
        let (block, region) = cfg.encoder_slots_mib();
        assert_eq!(
            q.block_options().workers,
            cfg.workers - (region + 1).div_ceil(block)
        );
        assert_eq!(q.occupied_slots(region), 2);
        q.staged = Some(RegionJob {
            key: [3; 32],
            raw: Vec::with_capacity(block << 20),
            base: None,
        });
        assert_eq!(
            q.block_options().workers,
            cfg.workers - (region + block + 1).div_ceil(block)
        );
    });
}

#[test]
fn lookahead_only_borrows_small_completed_frames() -> Result<()> {
    // 手动交回后序任务，固定乱序完成的顺序，避免通过 sleep 猜测线程调度。
    std::thread::scope(|scope| -> Result<()> {
        let cfg = Options {
            region_workers: 2,
            ..Options::default()
        };
        let mut q = RegionQueue::new(scope, cfg, None, None);
        let (worker, _rx) = std::sync::mpsc::channel();
        q.running
            .push_back(([0; 32], 1, RegionState::Encoding(worker.clone())));
        for (index, capacity) in [SMALL_FRAME_BYTES + 1, SMALL_FRAME_BYTES, 1, 1]
            .into_iter()
            .enumerate()
        {
            let key = [index as u8 + 1; 32];
            q.running
                .push_back((key, 1, RegionState::Encoding(worker.clone())));
            let mut bytes = Vec::with_capacity(capacity);
            bytes.push(0);
            q.sender
                .send((
                    key,
                    Ok(Frame {
                        tag: 13,
                        inner: 1,
                        bytes,
                    }),
                ))
                .unwrap();
            q.receive(true)?;
            if index == 0 {
                assert!(!q.can_look_ahead());
                q.running.pop_back();
            } else {
                assert_eq!(q.can_look_ahead(), index <= EXTRA_FRAMES);
            }
        }
        // 队尾已有结果时，队首的错误仍须中止本次发布。
        let db = Connection::open_in_memory()?;
        q.sender
            .send(([0; 32], Err(anyhow::anyhow!("test encoder failure"))))
            .unwrap();
        assert_eq!(
            q.write_front(&db).unwrap_err().to_string(),
            "test encoder failure"
        );
        Ok(())
    })
}

fn whole_regions_enabled(cfg: Options) -> bool {
    cfg.region_workers > 0 && cfg.mca && cfg.mode != crate::codec::CompressionMode::Store
}

pub(crate) fn region_eligible(path: &Path, size: u64, cfg: Options) -> bool {
    whole_regions_enabled(cfg)
        && (8192..=crate::region::MAX_REGION as u64).contains(&size)
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mca"))
}

pub(crate) fn region_bytes(
    db: &Connection,
    raw: Vec<u8>,
    path: &Path,
    rel: &str,
    pending: &mut RegionQueue<'_, '_>,
) -> Result<Key> {
    let key = store::digest(DATA, &raw);
    if store::exists(db, &key)? || pending.contains(&key) {
        return Ok(key);
    }
    // 扩展名只筛选候选文件。布局不合法时从同一份原始字节走普通分块路径。
    if !crate::region::valid(&raw) {
        let size = raw.len() as u64;
        crate::metrics::add(&crate::metrics::FALLBACK_BYTES, size);
        return blocks(db, raw.as_slice(), path, rel, size, pending);
    }
    let prior: Option<Key> = db.prepare_cached("SELECT root FROM hints JOIN objects ON key=root JOIN frames USING(id) WHERE path=(?1 || ?2) AND kind=0 AND codec BETWEEN 9 AND 14")?.query_row([pending.hint_prefix, rel], |r| r.get(0)).optional()?;
    let base = prior
        .map(|k| store::DecodeJob::read_for_extension(db, k).map(|job| job.map(|j| (k, j))))
        .transpose()?
        .flatten();
    pending.push(RegionJob { key, raw, base })?;
    Ok(key)
}

#[cfg(test)]
pub fn run(db: &mut Connection, repo: &Path, src: &Path, cfg: Options) -> Result<i64> {
    tracked(
        db,
        repo,
        src,
        cfg,
        Tracking::default(),
        store::SnapshotMetadata::manual(),
    )
}

type WarningSink<'a> = dyn Fn(&str) -> Result<()> + 'a;

#[derive(Default)]
pub struct Tracking<'a> {
    pub io: Option<&'a LiveIo>,
    pub parents: Option<&'a mut store::RegionParents>,
    pub trackers: &'a mut [crate::tracking::Tracker],
    pub request: Option<&'a str>,
    pub live_world: bool,
    pub extra_worlds: &'a [std::path::PathBuf],
    pub on_source_warning: Option<&'a WarningSink<'a>>,
}

pub fn tracked(
    db: &mut Connection,
    repo: &Path,
    src: &Path,
    cfg: Options,
    tracking: Tracking<'_>,
    metadata: store::SnapshotMetadata,
) -> Result<i64> {
    let online = tracking.live_world;
    let result = tracked_inner(db, repo, src, cfg, tracking, metadata);
    // 写锁仍由调用者持有。只有确认 SQLite 与已发布目录一致，才可回收中止事务的分卷尾部。
    if online
        && let Err(error) = &result
        && error.is::<LiveCaptureFailure>()
    {
        crate::volume::discard_unpublished(db)
            .with_context(|| format!("{error:#}; reclaiming unpublished data"))?;
    }
    result
}

#[derive(Debug)]
struct LiveCaptureFailure;
impl std::fmt::Display for LiveCaptureFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("online backup interrupted")
    }
}

fn tracked_inner(
    db: &mut Connection,
    repo: &Path,
    src: &Path,
    cfg: Options,
    tracking: Tracking<'_>,
    snapshot_metadata: store::SnapshotMetadata,
) -> Result<i64> {
    let Tracking {
        io,
        trackers,
        mut parents,
        request,
        live_world,
        on_source_warning,
        extra_worlds,
    } = tracking;
    let repo = repo.canonicalize()?;
    crate::volume::discard_unpublished(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let grouped = !extra_worlds.is_empty();
    let mut worlds: Vec<_> = std::iter::once(src)
        .chain(extra_worlds.iter().map(|p| p.as_path()))
        .enumerate()
        .collect();
    if grouped {
        worlds.sort_by(|a, b| {
            a.1.file_name()
                .and_then(|n| n.to_str())
                .cmp(&b.1.file_name().and_then(|n| n.to_str()))
        });
        tx.execute_batch("CREATE TEMP TABLE group_hints(path TEXT PRIMARY KEY, root BLOB NOT NULL) WITHOUT ROWID")?;
    }
    tx.execute_batch("CREATE TEMP TABLE prior(pos INTEGER PRIMARY KEY,key BLOB)")?;
    let mut captured = Vec::new();
    let mut directory = Builder::new(DIR, cfg);
    let scratch_stats = LiveIo::default();
    let io = io.unwrap_or(&scratch_stats);
    let mut root = [0; 32];
    let mut total_bytes = 0u64;
    let mut verify_workers = 1;
    for (i, (world_index, src)) in worlds.into_iter().enumerate() {
        let mut tracker = trackers.get_mut(world_index);
        ensure!(metadata(src)?.is_dir(), "source must be a directory");
        let offline = (!live_world)
            .then(|| offline::Source::new(src))
            .transpose()?;
        let canonical = src.canonicalize()?;
        if grouped {
            ensure!(canonical == src, "world path replaced: {}", src.display());
        }
        let src = canonical;
        ensure!(
            !repo.starts_with(&src) && !src.starts_with(&repo),
            "source and repository must be disjoint"
        );
        let name = src.file_name().and_then(|s| s.to_str());
        let prefix = if grouped {
            let name = name.context("world needs a name")?;
            tree::valid_name(name)?;
            format!("{name}{}", std::path::MAIN_SEPARATOR)
        } else {
            String::new()
        };
        if let Some(t) = tracker.as_deref_mut() {
            t.begin(&tx, &src, cfg)?;
        }
        tx.execute_batch("CREATE TEMP TABLE scan(id INTEGER PRIMARY KEY,parent INTEGER,name TEXT,rel TEXT,dir INTEGER,size INTEGER,mtime INTEGER,node BLOB,version BLOB,content BLOB, UNIQUE(parent,name));")?;
        let mut warnings = live::Warnings::default();
        let bytes = {
            let _t = crate::metrics::time(&crate::metrics::SCAN_US);
            if let Some(source) = &offline {
                source.scan(&tx, usize::from(grouped))?
            } else {
                scan_live(&tx, &src, &mut warnings, usize::from(grouped))?
            }
        };
        #[cfg(test)]
        if let Some(hook) = offline::AFTER_SCAN.take() {
            hook(&src);
        }
        let fitted = cfg.fit(bytes);
        let persistent_regions = parents.is_some() && whole_regions_enabled(fitted);
        let mut budget = crate::resources::WorkerBudget::for_backup(cfg, bytes, persistent_regions);
        let auto_regions = cfg.memory_mib.is_none() && whole_regions_enabled(fitted);
        let first_regions = auto_regions
            && !tx.query_one("SELECT EXISTS(SELECT 1 FROM snapshots)", [], |r| {
                r.get::<_, bool>(0)
            })?;
        if first_regions {
            // 候选只用于估算并发。实际编码仍逐个检查 MCA 布局，损坏或伪装的文件照常备份。
            let candidates: usize = tx.query_one(
            "SELECT count(*) FROM (SELECT 1 FROM scan WHERE dir=0 AND size BETWEEN 8192 AND ?1 AND lower(substr(name,-4))='.mca' LIMIT ?2)",
            (crate::region::MAX_REGION, budget.cores), |r| r.get(0),
        )?;
            if candidates > 1
                && let Some(free) = crate::resources::available_mib()
            {
                budget.tune_region_budget(fitted.encoder_slots_mib().1, candidates, free);
            }
        }
        if let Some(cache) = parents.as_deref_mut() {
            cache.resize(budget.cache_bytes);
        }
        verify_workers = verify_workers.max(budget.verify_workers().min(16));
        let cfg = budget.encoding_options(fitted);
        if crate::metrics::enabled() {
            eprintln!(
                "backup_memory_mib={} mca_cache_limit_mib={} region_workers={}",
                budget.memory_mib.unwrap_or(0),
                budget.cache_bytes >> 20,
                cfg.region_workers
            );
        }
        let parents = parents.as_deref().filter(|_| budget.cache_bytes > 0);
        let online = if live_world {
            Some(live::Reader {
                io,
                db: &tx,
                repo: &repo,
                cfg,
                policy: live::Policy::load(&repo)?,
                source: OfflineSource::new(&src)?,
                warnings: std::cell::RefCell::new(&mut warnings),
            })
        } else {
            None
        };
        std::thread::scope(|scope| {
            let mut pending = RegionQueue::new(scope, cfg, parents, None);
            pending.hint_prefix = &prefix;
            if auto_regions
                && !first_regions
                && cfg.region_workers < budget.cores.min(crate::resources::AUTO_REGION_SLOTS)
            {
                pending.burst_budget = Some(budget);
            }
            write_files(
                &tx,
                &src,
                &mut pending,
                online.as_ref(),
                offline.as_ref(),
                &mut tracker,
            )
        })?;
        if live_world {
            tx.execute("DELETE FROM scan WHERE dir=0 AND node IS NULL", [])?;
        }
        build_directories(&tx, cfg)?;
        root = tx.query_one("SELECT node FROM scan WHERE parent=0", [], |r| r.get(0))?;
        if grouped {
            directory.push(&tx, name, root)?;
        }
        total_bytes = total_bytes.checked_add(bytes).context("source too large")?;
        drop(online);
        if grouped {
            tx.execute("INSERT INTO group_hints SELECT ?1 || rel,node FROM scan WHERE dir=0 AND lower(substr(name,-4))='.mca'", [&prefix])?;
            // 保留逐文件见证和目录索引，全部世界捕获完毕后再一起复核并发布。
            tx.execute_batch(&format!("ALTER TABLE scan RENAME TO scan_{i}"))?;
        }
        captured.push((world_index, src, offline, warnings));
    }
    if grouped {
        root = directory.finish(&tx)?;
    }
    if cfg.strict {
        crate::maintenance::strict_root(
            &tx,
            root,
            (total_bytes / 8).min(64 << 20) as usize,
            verify_workers,
        )?;
    }
    let created = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs() as i64;
    let id = store::publish_at_with_metadata(&tx, root, created, &snapshot_metadata)?;
    if let Some(req) = request {
        store::receipt(&tx, req, &id.to_string())?;
    }
    if grouped {
        tx.execute_batch("DELETE FROM hints; INSERT INTO hints SELECT * FROM group_hints; DROP TABLE group_hints; DROP TABLE prior")?;
    } else {
        tx.execute_batch("CREATE TEMP TABLE next_hint(path TEXT PRIMARY KEY,root BLOB NOT NULL) WITHOUT ROWID; INSERT INTO next_hint SELECT rel,node FROM scan WHERE dir=0 AND lower(substr(name,-4))='.mca'; DELETE FROM hints WHERE path NOT IN (SELECT path FROM next_hint); INSERT INTO hints SELECT path,root FROM next_hint WHERE true ON CONFLICT(path) DO UPDATE SET root=excluded.root WHERE root<>excluded.root; DROP TABLE next_hint; DROP TABLE prior;")?;
    }
    let _t = crate::metrics::time(&crate::metrics::COMMIT_US);
    crate::volume::commit_checked(tx, |tx| {
        let check = crate::metrics::time(&crate::metrics::SOURCE_RECHECK_US);
        for (i, (world_index, src, offline, mut warnings)) in captured.into_iter().enumerate() {
            if grouped {
                tx.execute_batch(&format!("ALTER TABLE scan_{i} RENAME TO scan"))?;
                ensure!(
                    src.canonicalize()? == src && metadata(&src)?.is_dir(),
                    "world root replaced"
                );
            }
            if let Some(source) = &offline {
                source.validate(tx)?;
            }
            if let Some(t) = trackers.get_mut(world_index)
                && let Err(e) = t.validate(&src)
            {
                warnings.add(
                    &src,
                    format!("增量依据已变化，保留捕获结果并清空缓存（{e:#}）"),
                );
                t.reset();
            }
            if live_world {
                live::validate(tx, &src, io, &mut warnings)?;
            }
            if let Some(message) = warnings.message() {
                if let Some(record) = on_source_warning {
                    record(&message).context(LiveCaptureFailure)?;
                } else {
                    eprintln!("{message}");
                }
            }
            tx.execute_batch("DROP TABLE scan")?;
        }
        drop(check);
        Ok(())
    })?;
    for t in trackers {
        t.committed(id, root);
    }
    Ok(id)
}
fn write_files(
    tx: &Connection,
    src: &Path,
    pending: &mut RegionQueue<'_, '_>,
    online: Option<&live::Reader<'_>>,
    offline: Option<&offline::Source>,
    tracker: &mut Option<&mut crate::tracking::Tracker>,
) -> Result<()> {
    let mut files = tx.prepare("SELECT id,rel,size,version FROM scan WHERE dir=0 ORDER BY id")?;
    let mut rows = files.query([])?;
    while let Some(r) = rows.next()? {
        let rel: String = r.get(1)?;
        let path = src.join(&rel);
        let (key, version, content) = if let Some(online) = online {
            match online.file(&path, &rel, tracker.as_deref_mut(), pending) {
                Ok((key, witness)) => (key, Some(witness.version), witness.content),
                Err(e) if e.is::<live::SourceIssue>() => {
                    online
                        .warnings
                        .borrow_mut()
                        .add(&path, format!("未收录（{e:#}）"));
                    continue;
                }
                Err(e) => return Err(e.context(format!("online capture: {rel}"))),
            }
        } else {
            let token = r.get::<_, Vec<u8>>(3)?;
            let source = offline.context("missing offline source")?;
            let key = source
                .encode(tx, &rel, r.get(2)?, &token, pending)
                .with_context(|| format!("offline capture: {rel}"))?;
            (key, Some(token), None)
        };
        pending.make_room(tx)?;
        tx.prepare_cached("UPDATE scan SET node=?,version=?,content=? WHERE id=?")?
            .execute(params![key, version, content, r.get::<_, i64>(0)?])?;
    }
    pending.flush(tx)
}
fn build_directories(tx: &Connection, cfg: Options) -> Result<()> {
    let mut dirs = tx.prepare("SELECT id FROM scan WHERE dir=1 ORDER BY id DESC")?;
    let mut rows = dirs.query([])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let mut tree = Builder::new(DIR, cfg);
        let mut child =
            tx.prepare_cached("SELECT name,node FROM scan WHERE parent=? ORDER BY name")?;
        let mut entries = child.query([id])?;
        while let Some(e) = entries.next()? {
            tree.push(tx, Some(e.get_ref(0)?.as_str()?), e.get(1)?)?;
        }
        let key = tree.finish(tx)?;
        tx.prepare_cached("UPDATE scan SET node=? WHERE id=?")?
            .execute(params![key, id])?;
    }
    Ok(())
}
pub fn absent(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Ok(_) => anyhow::bail!("destination already exists: {}", p.display()),
        Err(e) => Err(e.into()),
    }
}
