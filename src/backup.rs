mod live;
pub(crate) use live::LiveIo;
mod version;
use crate::{
    codec::{BLOCK, Frame, Options},
    store::{self, Key},
    tree::{self, Builder, DATA, DIR, FILE},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    fs::{self, File, Metadata},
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
fn scan(db: &Connection, root: &Path, live_world: bool) -> Result<u64> {
    let mut size = 0u64;
    let mut rel = std::path::PathBuf::new();
    let mut dirs: Vec<(i64, fs::ReadDir)> = Vec::new();
    let mut insert =
        db.prepare_cached("INSERT INTO scan(parent,name,rel,dir,size,mtime) VALUES(?,?,?,?,?,?)")?;
    loop {
        let (parent, name) = if let Some((id, entries)) = dirs.last_mut() {
            let Some(entry) = entries.next().transpose()? else {
                dirs.pop();
                rel.pop();
                if dirs.is_empty() {
                    break;
                }
                continue;
            };
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("non-UTF-8 filename"))?;
            if live_world && rel.as_os_str().is_empty() && name == "session.lock" {
                continue;
            }
            tree::valid_name(&name)?;
            rel.push(&name);
            (*id, name)
        } else {
            (0, String::new())
        };
        let path = root.join(&rel);
        let m = metadata(&path)?;
        if m.is_dir() {
            tree::check_dir_depth(dirs.len()).with_context(|| path.display().to_string())?;
        }
        insert.execute(params![
            parent,
            name,
            rel.to_str(),
            m.is_dir(),
            m.len(),
            stamp(&m)?
        ])?;
        if m.is_dir() {
            dirs.push((db.last_insert_rowid(), fs::read_dir(path)?));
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
fn file(
    db: &Connection,
    mut src: File,
    path: &Path,
    rel: &str,
    size: u64,
    mtime: i64,
    cfg: Options,
) -> Result<Key> {
    let meta = src.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == size && stamp(&meta)? == mtime,
        "source changed"
    );
    let key = blocks(db, &mut src, path, rel, size, cfg)?;
    ensure!(
        stamp(&src.metadata()?)? == mtime,
        "source changed during backup"
    );
    Ok(key)
}

pub(crate) fn blocks(
    db: &Connection,
    mut src: impl Read,
    path: &Path,
    rel: &str,
    size: u64,
    cfg: Options,
) -> Result<Key> {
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
                            "SELECT root FROM hints JOIN objects ON key=root WHERE path=?",
                        )?
                        .query_row([rel], |r| r.get(0))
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

// 一个快照一个作用域。前端只保留最后一份待编码输入；更早的任务和输入读取重叠。
// SQLite 可见性仍按原批次推进，重复键、基线选择和落盘顺序不依赖线程完成顺序。
pub(crate) struct RegionQueue<'s, 'env> {
    scope: &'s std::thread::Scope<'s, 'env>,
    cfg: Options,
    parents: Option<&'s store::RegionParents>,
    source: Option<&'s dyn store::ParentSource>,
    staged: Option<RegionJob>,
    running: Vec<(Key, usize, std::thread::ScopedJoinHandle<'s, Result<Frame>>)>,
}

impl<'s, 'env> RegionQueue<'s, 'env> {
    pub(crate) fn new(
        scope: &'s std::thread::Scope<'s, 'env>,
        cfg: Options,
        parents: Option<&'s store::RegionParents>,
        source: Option<&'s dyn store::ParentSource>,
    ) -> Self {
        Self {
            scope,
            cfg,
            parents,
            source,
            staged: None,
            running: Vec::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.running.len() + usize::from(self.staged.is_some())
    }

    fn active(&self) -> usize {
        self.running
            .iter()
            .filter(|(_, _, t)| !t.is_finished())
            .count()
    }

    pub(crate) fn block_options(&self) -> Options {
        // 同一前端可能接着处理普通文件。预算中一个 MCA 槽按 256 MiB、块槽按 32 MiB 估算。
        let workers = self.cfg.workers.saturating_sub(self.active() * 8).max(1);
        Options {
            workers,
            ..self.cfg
        }
    }

    fn contains(&self, key: &Key) -> bool {
        self.staged.as_ref().is_some_and(|j| j.key == *key)
            || self.running.iter().any(|(k, ..)| k == key)
    }

    fn push(&mut self, job: RegionJob) {
        if let Some(prev) = self.staged.replace(job) {
            self.start(prev, 1);
        }
    }

    fn start(&mut self, RegionJob { key, raw, base }: RegionJob, lanes: usize) {
        let (parents, source) = (self.parents, self.source);
        let cfg = Options {
            recipe_workers: lanes,
            ..self.cfg
        };
        let n = raw.len();
        self.running.push((
            key,
            n,
            self.scope.spawn(move || -> Result<Frame> {
                if let Some(cache) = parents {
                    return cache.encode_region(key, raw, base, cfg, source);
                }
                let base = base
                    .map(|(k, j)| {
                        let _t = crate::metrics::time(&crate::metrics::PARENT_DECODE_US);
                        j.decode().map(|(_, b, _)| (k, b))
                    })
                    .transpose()?;
                Frame::region(&raw, cfg, base.as_ref().map(|(k, b)| (*k, b.as_slice())))
            }),
        ));
    }

    pub(crate) fn flush(&mut self, db: &Connection) -> Result<()> {
        if let Some(last) = self.staged.take() {
            // 零星改动的单个大区仍可独占配方并行度；其余未完成的文件各留一个槽。
            let active = self.active();
            self.start(last, self.cfg.recipe_workers.saturating_sub(active).max(1));
        }
        for (key, n, thread) in self.running.drain(..) {
            let wait = crate::metrics::time(&crate::metrics::REGION_WAIT_US);
            let frame = thread
                .join()
                .map_err(|_| anyhow::anyhow!("region encoder stopped"))??;
            drop(wait);
            store::insert(db, key, DATA, n, frame)?;
        }
        Ok(())
    }
}

fn try_region(
    db: &Connection,
    input: (&Path, File),
    rel: &str,
    size: u64,
    mtime: i64,
    pending: &mut RegionQueue<'_, '_>,
) -> Result<Key> {
    let (path, mut src) = input;
    let meta = src.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == size && stamp(&meta)? == mtime,
        "source changed: {}",
        path.display()
    );
    let mut raw = vec![0; size as usize];
    let timing = crate::metrics::time(&crate::metrics::SOURCE_READ_HASH_US);
    src.read_exact(&mut raw)?;
    ensure!(
        src.read(&mut [0])? == 0 && stamp(&src.metadata()?)? == mtime,
        "region changed during backup: {}",
        path.display()
    );
    drop(timing);
    let key = region_bytes(db, raw, path, rel, pending)?;
    ensure!(
        stamp(&src.metadata()?)? == mtime,
        "source changed during backup"
    );
    Ok(key)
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
        return blocks(db, raw.as_slice(), path, rel, size, pending.block_options());
    }
    let prior: Option<Key> = db.prepare_cached("SELECT root FROM hints JOIN objects ON key=root JOIN frames USING(id) WHERE path=? AND kind=0 AND codec BETWEEN 9 AND 14")?.query_row([rel], |r| r.get(0)).optional()?;
    let base = prior
        .map(|k| store::DecodeJob::read_for_extension(db, k).map(|job| job.map(|j| (k, j))))
        .transpose()?
        .flatten();
    pending.push(RegionJob { key, raw, base });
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

#[derive(Clone, Copy)]
pub struct PrimeImport<'a> {
    pub source: &'a str,
    pub fingerprint: Key,
    pub source_id: i64,
    pub source_created: i64,
}

#[derive(Default)]
pub struct Tracking<'a> {
    pub io: Option<&'a LiveIo>,
    pub parents: Option<&'a mut store::RegionParents>,
    pub tracker: Option<&'a mut crate::tracking::Tracker>,
    pub request: Option<&'a str>,
    pub live_world: bool,
}

struct Publication<'a> {
    created: Option<i64>,
    prime_import: Option<PrimeImport<'a>>,
    metadata: store::SnapshotMetadata,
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
    let result = tracked_inner(
        db,
        repo,
        src,
        cfg,
        tracking,
        Publication {
            created: None,
            prime_import: None,
            metadata,
        },
    );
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

pub fn import_prime_backup(
    db: &mut Connection,
    repo: &Path,
    src: &Path,
    cfg: Options,
    imported: PrimeImport<'_>,
) -> Result<i64> {
    ensure!(imported.source_id > 0, "Prime Backup ID must be positive");
    tracked_inner(
        db,
        repo,
        src,
        cfg,
        Tracking::default(),
        Publication {
            created: Some(imported.source_created),
            metadata: store::SnapshotMetadata::new(
                store::SnapshotKind::Imported,
                format!("Imported from Prime Backup #{}", imported.source_id),
            )?,
            prime_import: Some(imported),
        },
    )
}

fn tracked_inner(
    db: &mut Connection,
    repo: &Path,
    src: &Path,
    cfg: Options,
    tracking: Tracking<'_>,
    publication: Publication<'_>,
) -> Result<i64> {
    let Tracking {
        io,
        mut tracker,
        mut parents,
        request,
        live_world,
    } = tracking;
    ensure!(metadata(src)?.is_dir(), "source must be a directory");
    let src = src.canonicalize()?;
    let repo = repo.canonicalize()?;
    ensure!(
        !repo.starts_with(&src) && !src.starts_with(&repo),
        "source and repository must be disjoint"
    );
    crate::volume::prepare_append(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(imported) = publication.prime_import
        && let Some(existing) = store::prime_import_status(
            &tx,
            imported.source,
            &imported.fingerprint,
            imported.source_id,
            imported.source_created,
        )?
    {
        return Ok(existing);
    }
    if let Some(t) = tracker.as_deref_mut() {
        t.begin(&tx, &src, cfg)?;
    }
    tx.execute_batch("CREATE TEMP TABLE prior(pos INTEGER PRIMARY KEY,key BLOB); CREATE TEMP TABLE scan(id INTEGER PRIMARY KEY,parent INTEGER,name TEXT,rel TEXT,dir INTEGER,size INTEGER,mtime INTEGER,node BLOB,version BLOB,content BLOB);CREATE UNIQUE INDEX temp.by_name ON scan(parent,name);")?;
    let bytes = {
        let _t = crate::metrics::time(&crate::metrics::SCAN_US);
        scan(&tx, &src, live_world)?
    };
    let fitted = cfg.fit(bytes);
    let persistent_regions = parents.is_some() && whole_regions_enabled(fitted);
    let budget = crate::resources::WorkerBudget::for_backup(cfg, bytes, persistent_regions);
    if let Some(cache) = parents.as_deref_mut() {
        cache.resize(budget.cache_bytes);
    }
    let cfg = budget.encoding_options(fitted);
    let parents = parents.as_deref().filter(|_| budget.cache_bytes > 0);
    let scratch_stats = LiveIo::default();
    let io = io.unwrap_or(&scratch_stats);
    let online = if live_world {
        Some(live::Reader {
            io,
            db: &tx,
            repo: &repo,
            cfg,
            policy: live::Policy::load(&repo)?,
        })
    } else {
        None
    };
    std::thread::scope(|scope| -> Result<()> {
        let mut pending = RegionQueue::new(scope, cfg, parents, None);
        let mut files = tx.prepare("SELECT id,rel,size,mtime FROM scan WHERE dir=0 ORDER BY id")?;
        let mut rows = files.query([])?;
        while let Some(r) = rows.next()? {
            let rel: String = r.get(1)?;
            let path = src.join(&rel);
            let (size, mtime) = (r.get(2)?, r.get(3)?);
            let (key, version, content) = if let Some(online) = &online {
                let (key, version) = online
                    .file(&path, &rel, tracker.as_deref_mut(), &mut pending)
                    .with_context(|| format!("online capture: {rel}"))
                    .context(LiveCaptureFailure)?;
                (key, Some(version.version), version.content)
            } else {
                let f = File::open(&path).with_context(|| path.display().to_string())?;
                crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
                let key = if region_eligible(&path, size, cfg) {
                    try_region(&tx, (&path, f), &rel, size, mtime, &mut pending)
                } else {
                    file(&tx, f, &path, &rel, size, mtime, pending.block_options())
                }
                .with_context(|| path.display().to_string())?;
                (key, None, None)
            };
            if pending.len() > 0 && pending.len() >= cfg.region_workers {
                pending.flush(&tx)?;
            }
            tx.prepare_cached("UPDATE scan SET node=?,version=?,content=? WHERE id=?")?
                .execute(params![key, version, content, r.get::<_, i64>(0)?])?;
        }
        pending.flush(&tx)
    })?;
    {
        let mut dirs = tx.prepare("SELECT id,rel,mtime FROM scan WHERE dir=1 ORDER BY id DESC")?;
        let mut rows = dirs.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let path = src.join(r.get::<_, String>(1)?);
            if online.is_none() {
                let m = metadata(&path)?;
                ensure!(
                    m.is_dir() && stamp(&m)? == r.get::<_, i64>(2)?,
                    "directory changed: {}",
                    path.display()
                );
            }
            let mut tree = Builder::new(DIR, cfg);
            let mut child =
                tx.prepare_cached("SELECT name,node FROM scan WHERE parent=? ORDER BY name")?;
            let mut entries = child.query([id])?;
            while let Some(e) = entries.next()? {
                tree.push(&tx, Some(e.get_ref(0)?.as_str()?), e.get(1)?)?;
            }
            let key = tree.finish(&tx)?;
            tx.prepare_cached("UPDATE scan SET node=? WHERE id=?")?
                .execute(params![key, id])?;
        }
    }
    let root = tx.query_one("SELECT node FROM scan WHERE parent=0", [], |r| r.get(0))?;
    if cfg.strict {
        crate::maintenance::strict_root(&tx, root, (bytes / 8).min(64 << 20) as usize)?;
    }
    let created = match publication.created {
        Some(timestamp) => timestamp,
        None => std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs() as i64,
    };
    let id = store::publish_at_with_metadata(&tx, root, created, &publication.metadata)?;
    if let Some(imported) = publication.prime_import {
        store::record_prime_import(
            &tx,
            imported.source,
            &imported.fingerprint,
            imported.source_id,
            imported.source_created,
            id,
        )?;
    }
    if let Some(req) = request {
        store::receipt(&tx, req, &id.to_string())?;
    }
    tx.execute_batch("CREATE TEMP TABLE next_hint(path TEXT PRIMARY KEY,root BLOB NOT NULL) WITHOUT ROWID; INSERT INTO next_hint SELECT rel,node FROM scan WHERE dir=0 AND lower(substr(name,-4))='.mca'; DELETE FROM hints WHERE path NOT IN (SELECT path FROM next_hint); INSERT INTO hints SELECT path,root FROM next_hint WHERE true ON CONFLICT(path) DO UPDATE SET root=excluded.root WHERE root<>excluded.root; DROP TABLE next_hint; DROP TABLE prior;")?;
    let _t = crate::metrics::time(&crate::metrics::COMMIT_US);
    let policy = online.map(|r| r.policy);
    crate::volume::commit_checked(tx, |tx| {
        let check = crate::metrics::time(&crate::metrics::SOURCE_RECHECK_US);
        if let Some(t) = tracker.as_deref_mut() {
            t.validate(&src).context(LiveCaptureFailure)?;
        }
        if let Some(policy) = policy {
            policy.validate(tx, &src, io).context(LiveCaptureFailure)?;
        }
        drop(check);
        tx.execute_batch("DROP TABLE scan")?;
        Ok(())
    })?;
    if let Some(t) = tracker {
        t.committed(id, root);
    }
    Ok(id)
}
pub fn absent(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Ok(_) => anyhow::bail!("destination already exists: {}", p.display()),
        Err(e) => Err(e.into()),
    }
}
