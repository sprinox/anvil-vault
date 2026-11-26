use crate::{
    codec::{BLOCK, Frame, Options},
    tree,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    collections::VecDeque,
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub type Key = [u8; 32];
const APP_ID: i32 = 0x41564c54;
const DB: &str = "vault.db";
pub const DEFAULT_CONFIG: &str = "# Anvil Vault v2\ncompression=zstd\npreprocess=exact-zlib\nworkers=4\n# Unix online backups: full (default), mtime, watch; see docs/SERVICE.md\n# unix_tracking=full\n";
pub const MAX_REGION_DELTAS: usize = 12;
const MAX_PARENT_BYTES: usize = 32 << 20;
const SCHEMA:&str="
 CREATE TABLE objects(id INTEGER PRIMARY KEY, key BLOB NOT NULL UNIQUE CHECK(length(key)=32), refs INTEGER NOT NULL CHECK(refs>=0), kind INTEGER NOT NULL CHECK(kind BETWEEN 0 AND 4)) STRICT;
 CREATE TABLE hints(path TEXT PRIMARY KEY, root BLOB NOT NULL) WITHOUT ROWID;
 CREATE INDEX unused ON objects(id) WHERE refs=0;
 CREATE TABLE frames(id INTEGER PRIMARY KEY REFERENCES objects(id) ON DELETE CASCADE, size INTEGER NOT NULL, codec INTEGER NOT NULL, inner_size INTEGER NOT NULL, seal BLOB NOT NULL, data BLOB NOT NULL) STRICT;
 CREATE TABLE snapshots(id INTEGER PRIMARY KEY AUTOINCREMENT, created INTEGER NOT NULL, root BLOB NOT NULL REFERENCES objects(key), seal BLOB NOT NULL) STRICT; CREATE INDEX snapshot_roots ON snapshots(root);
 CREATE TABLE prime_import_sources(source TEXT PRIMARY KEY, fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32)) STRICT, WITHOUT ROWID;
 CREATE TABLE prime_imports(source TEXT NOT NULL REFERENCES prime_import_sources(source), source_id INTEGER NOT NULL CHECK(source_id>0), source_created INTEGER NOT NULL, snapshot INTEGER UNIQUE REFERENCES snapshots(id), PRIMARY KEY(source,source_id)) STRICT, WITHOUT ROWID;";
const PRIME_IMPORT_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS prime_import_sources(source TEXT PRIMARY KEY, fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32)) STRICT, WITHOUT ROWID; CREATE TABLE IF NOT EXISTS prime_imports(source TEXT NOT NULL REFERENCES prime_import_sources(source), source_id INTEGER NOT NULL CHECK(source_id>0), source_created INTEGER NOT NULL, snapshot INTEGER UNIQUE REFERENCES snapshots(id), PRIMARY KEY(source,source_id)) STRICT, WITHOUT ROWID; CREATE TABLE IF NOT EXISTS prime_import_blobs(source TEXT NOT NULL, hash BLOB NOT NULL, raw_size INTEGER NOT NULL, node BLOB NOT NULL CHECK(length(node)=32), PRIMARY KEY(source,hash)) STRICT, WITHOUT ROWID; CREATE TABLE IF NOT EXISTS prime_import_chunks(source TEXT NOT NULL, hash BLOB NOT NULL, raw_size INTEGER NOT NULL, blocks BLOB NOT NULL, PRIMARY KEY(source,hash)) STRICT, WITHOUT ROWID;";
pub fn init(path: &Path) -> Result<()> {
    fs::create_dir(path).context("init requires a new repository directory")?;
    fs::write(path.join("vault.conf"), DEFAULT_CONFIG)?;
    let mut db = Connection::open(path.join(DB))?;
    settings(&db)?;
    let tx = db.transaction()?;
    tx.pragma_update(None, "application_id", APP_ID)?;
    tx.pragma_update(None, "user_version", 2)?;
    tx.execute_batch(SCHEMA)?;
    tx.commit()?;
    Ok(())
}
fn settings(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON; PRAGMA temp_store=FILE; PRAGMA cache_size=-4096; PRAGMA temp.cache_size=-1024; PRAGMA mmap_size=0; PRAGMA cell_size_check=ON;")?;
    Ok(())
}
pub fn open(root: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(root.join(DB), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    settings(&db)?;
    let app: i32 = db.query_one("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i32 = db.query_one("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        app == APP_ID && matches!(version, 1 | 2),
        "unsupported repository format"
    );
    let journal: String = db.query_one("PRAGMA journal_mode", [], |r| r.get(0))?;
    ensure!(journal == "delete", "unexpected journal mode");
    Ok(db)
}

/// A separate, permanent inode: do not lock the database file or unlink a live lock.
pub fn job_lock(root: &Path, writer: bool) -> Result<fs::File> {
    ensure!(root.join(DB).is_file(), "repository database not found");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("vault.lock"))?;
    let result = if writer {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match result {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("repository busy: conflicting job; no work started")
        }
        Err(e) => Err(e.into()),
    }
}
pub fn digest(kind: u8, raw: &[u8]) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"AV1:object");
    h.update(&[kind]);
    h.update(raw);
    *h.finalize().as_bytes()
}
pub fn receipt(db: &Connection, request: &str, result: &str) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS service_receipts(request TEXT PRIMARY KEY,result TEXT NOT NULL) WITHOUT ROWID")?;
    db.execute(
        "INSERT INTO service_receipts VALUES(?,?)",
        [request, result],
    )?;
    Ok(())
}
fn frame_seal(key: &Key, size: usize, f: &Frame) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"AV1:frame");
    h.update(key);
    h.update(&(size as u64).to_le_bytes());
    h.update(&[f.tag]);
    h.update(&(f.inner as u64).to_le_bytes());
    h.update(&f.bytes);
    *h.finalize().as_bytes()
}
pub fn exists(db: &Connection, key: &Key) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM objects WHERE key=?")?
        .exists([key])?)
}
pub fn adjust(db: &Connection, key: &Key, delta: i64) -> Result<()> {
    ensure!(
        db.prepare_cached("UPDATE objects SET refs=refs+?2 WHERE key=?1")?
            .execute(params![key, delta])?
            == 1,
        "missing referenced object"
    );
    Ok(())
}
pub fn insert(db: &Connection, key: Key, kind: u8, size: usize, f: Frame) -> Result<()> {
    let _t = crate::metrics::time(&crate::metrics::SQL_INSERT_US);
    let created = db
        .prepare_cached(
            "INSERT INTO objects(key,refs,kind) VALUES(?,0,?) ON CONFLICT(key) DO NOTHING",
        )?
        .execute(params![key, kind])?;
    if created > 0 {
        let id = db.last_insert_rowid();
        if let Some(base) = f.base()? {
            adjust(db, &base, 1)?;
        }
        db.prepare_cached("INSERT INTO frames VALUES(?,?,?,?,?,?)")?
            .execute(params![
                id,
                size,
                f.tag,
                f.inner,
                frame_seal(&key, size, &f),
                f.bytes
            ])?;
    }
    Ok(())
}
pub fn put_page(db: &Connection, kind: u8, raw: &[u8], cfg: Options) -> Result<Key> {
    let key = digest(kind, raw);
    if !exists(db, &key)? {
        insert(db, key, kind, raw.len(), Frame::encode(raw, false, cfg)?)?;
        tree::children(raw, kind, |_, child| adjust(db, &child, 1))?;
    }
    Ok(key)
}
pub fn stored(db: &Connection, key: &Key) -> Result<(u8, usize, Frame)> {
    let sql = "SELECT kind,size,seal,codec,inner_size,data FROM objects JOIN frames USING(id)
             WHERE key=?1 AND length(data)<=CASE WHEN kind=0 AND codec BETWEEN 9 AND 14 THEN ?3 ELSE ?2 END";
    let (kind, size, seal, frame): (u8, usize, Key, Frame) = db
        .prepare_cached(sql)?
        .query_row(params![key, BLOCK, crate::region::MAX_REGION], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                Frame {
                    tag: r.get(3)?,
                    inner: r.get(4)?,
                    bytes: r.get(5)?,
                },
            ))
        })
        .context("missing or invalid object frame")?;
    ensure!(
        frame_seal(key, size, &frame) == seal,
        "damaged stored frame"
    );
    Ok((kind, size, frame))
}
fn decode_full(key: &Key, kind: u8, size: usize, f: Frame) -> Result<Vec<u8>> {
    let bytes = f.decode(size)?;
    ensure!(digest(kind, &bytes) == *key, "object checksum mismatch");
    Ok(bytes)
}
pub fn anchor(db: &Connection, key: &Key) -> Result<Option<(Key, Vec<u8>)>> {
    let read = |k: &Key| {
        let _timer = crate::metrics::time(&crate::metrics::PARENT_READ_US);
        stored(db, k)
    };
    let (kind, size, f) = read(key)?;
    ensure!(kind == tree::DATA, "expected data anchor");
    if f.is_region() {
        return Ok(None);
    }
    let (anchor, size, frame) = if let Some(base) = f.base()? {
        let (kind, size, frame) = read(&base)?;
        ensure!(kind == tree::DATA, "expected data anchor");
        (base, size, frame)
    } else {
        (*key, size, f)
    };
    let _timer = crate::metrics::time(&crate::metrics::PARENT_DECODE_US);
    Ok(Some((anchor, decode_full(&anchor, kind, size, frame)?)))
}
pub fn load(db: &Connection, key: &Key) -> Result<(u8, Vec<u8>)> {
    let (kind, raw, _) = load_with_dependency(db, key)?;
    Ok((kind, raw))
}
pub fn load_with_dependency(db: &Connection, key: &Key) -> Result<(u8, Vec<u8>, Option<Key>)> {
    DecodeJob::read(db, *key)?.decode()
}

/// Fetch all disk inputs on the SQLite reader. Decoding can then run on a worker.
pub struct DecodeJob {
    layers: Vec<(Key, u8, usize, Frame)>,
}
impl DecodeJob {
    /// Prefixes are hints only. Never use this walk in place of authenticating a base.
    pub fn read_for_extension(db: &Connection, key: Key) -> Result<Option<Self>> {
        let _t = crate::metrics::time(&crate::metrics::PARENT_READ_US);
        let mut cursor = key;
        let mut total = 0usize;
        let mut meta = db.prepare_cached("SELECT codec,length(data),CASE WHEN codec IN (11,12) THEN substr(data,1,32) END FROM objects JOIN frames USING(id) WHERE key=? AND kind=0")?;
        for _ in 0..MAX_REGION_DELTAS {
            let (tag, len, base): (u8, usize, Option<Key>) =
                meta.query_row([cursor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            total = total.checked_add(len).context("parent length overflow")?;
            if total > MAX_PARENT_BYTES {
                break;
            }
            if let Some(k) = base {
                cursor = k;
            } else {
                ensure!(matches!(tag, 9 | 10 | 13 | 14), "bad region parent");
                let job = Self::read(db, key)?;
                ensure!(
                    job.is_region() && job.can_extend(),
                    "invalid region candidate"
                );
                return Ok(Some(job));
            }
        }
        crate::metrics::add(&crate::metrics::PARENT_REJECTS, 1);
        crate::metrics::add(&crate::metrics::PARENT_REJECT_BYTES, total as u64);
        Ok(None)
    }
    pub fn is_region(&self) -> bool {
        self.layers[0].3.is_region()
    }
    pub fn read(db: &Connection, mut key: Key) -> Result<Self> {
        let mut layers = Vec::new();
        let mut expected_region = None;
        loop {
            let (kind, size, frame) = stored(db, &key)?;
            let base = frame.base()?;
            ensure!(!frame.is_region() || kind == tree::DATA, "region manifest");
            if let Some(region) = expected_region {
                ensure!(
                    kind == tree::DATA && region == frame.is_region() && (region || base.is_none()),
                    "invalid delta anchor"
                );
            }
            expected_region = Some(frame.is_region());
            layers.push((key, kind, size, frame));
            let Some(next) = base else { break };
            ensure!(
                kind == tree::DATA && layers.len() <= MAX_REGION_DELTAS,
                "invalid delta chain"
            );
            key = next;
        }
        Ok(Self { layers })
    }
    pub fn can_extend(&self) -> bool {
        self.layers.len() <= MAX_REGION_DELTAS
            && self
                .layers
                .iter()
                .map(|(_, _, _, f)| f.bytes.len())
                .sum::<usize>()
                <= MAX_PARENT_BYTES
    }
    pub fn decode(self) -> Result<(u8, Vec<u8>, Option<Key>)> {
        let dependency = self.layers.get(1).map(|l| l.0);
        let mut layers = self.layers.into_iter().rev();
        let (key, kind, size, frame) = layers.next().context("empty decode job")?;
        let mut raw = decode_full(&key, kind, size, frame)?;
        for (key, kind, size, frame) in layers {
            raw = frame.apply_delta(&raw, size)?;
            ensure!(digest(kind, &raw) == key, "delta checksum mismatch");
        }
        Ok((kind, raw, dependency))
    }
}

struct CachedRegion {
    key: Key,
    raw: std::sync::Arc<Vec<u8>>,
    layers: usize,
    payload: usize,
}

/// Construct and drop inside one transaction. Own frames are always read and checked;
/// only an already authenticated ancestor may replace the rest of a chain.
pub struct AuditDecoder {
    cache: VecDeque<CachedRegion>,
    used: usize,
    budget: usize,
    pub peak_used: usize,
    pub hits: u64,
    pub missed_parents: u64,
    pub saved_layers: u64,
    pub saved_payload: u64,
}
impl AuditDecoder {
    pub fn new(budget: usize) -> Self {
        Self {
            cache: VecDeque::new(),
            used: 0,
            budget,
            peak_used: 0,
            hits: 0,
            missed_parents: 0,
            saved_layers: 0,
            saved_payload: 0,
        }
    }
    pub fn load(
        &mut self,
        db: &Connection,
        key: Key,
        cache_result: bool,
    ) -> Result<(u8, std::sync::Arc<Vec<u8>>, Option<Key>)> {
        use std::sync::Arc;
        let (kind, size, f) = stored(db, &key)?;
        let dep = f.base()?;
        let region = f.is_region();
        ensure!(
            !(region || dep.is_some()) || kind == tree::DATA,
            "invalid manifest codec"
        );
        let mut total = f.bytes.len();
        let mut count = 1;
        let mut patches = Vec::new();
        let mut cur = (key, size, f);
        let mut raw = loop {
            let Some(parent) = cur.2.base()? else {
                break Arc::new(decode_full(&cur.0, kind, cur.1, cur.2)?);
            };
            patches.push(cur);
            if region && let Some(i) = self.cache.iter().position(|c| c.key == parent) {
                let item = self.cache.remove(i).unwrap();
                count += item.layers;
                self.hits += 1;
                self.saved_layers += item.layers as u64;
                self.saved_payload += item.payload as u64;
                total += item.payload;
                let bytes = Arc::clone(&item.raw);
                self.cache.push_back(item);
                break bytes;
            }
            if region {
                self.missed_parents += 1;
            }
            ensure!(count <= MAX_REGION_DELTAS, "invalid delta chain");
            let (pk, ps, pf) = stored(db, &parent)?;
            ensure!(
                pk == tree::DATA && pf.is_region() == region && (region || pf.base()?.is_none()),
                "invalid delta anchor"
            );
            count += 1;
            total += pf.bytes.len();
            cur = (parent, ps, pf);
        };
        ensure!(count <= MAX_REGION_DELTAS + 1, "invalid delta chain");
        for (k, s, f) in patches.into_iter().rev() {
            let decoded = f.apply_delta(&raw, s)?;
            ensure!(digest(kind, &decoded) == k, "delta checksum mismatch");
            raw = Arc::new(decoded);
        }
        let cost = raw.capacity() + std::mem::size_of::<CachedRegion>() + 64;
        if region && cache_result && cost <= self.budget {
            while self.used > self.budget - cost {
                let old = self.cache.pop_front().unwrap();
                self.used -= old.raw.capacity() + std::mem::size_of::<CachedRegion>() + 64;
            }
            self.used += cost;
            self.peak_used = self.peak_used.max(self.used);
            self.cache.push_back(CachedRegion {
                key,
                raw: Arc::clone(&raw),
                layers: count,
                payload: total,
            });
        }
        Ok((kind, raw, dep))
    }
}
fn snapshot_seal(id: i64, time: i64, root: &Key) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"AV1:snapshot");
    h.update(&id.to_le_bytes());
    h.update(&time.to_le_bytes());
    h.update(root);
    *h.finalize().as_bytes()
}
pub fn publish(db: &Connection, root: Key) -> Result<i64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    publish_at(db, root, now)
}
pub fn publish_at(db: &Connection, root: Key, created: i64) -> Result<i64> {
    db.execute(
        "INSERT INTO snapshots(created,root,seal) VALUES(?,?,x'')",
        params![created, root],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "UPDATE snapshots SET seal=? WHERE id=?",
        params![snapshot_seal(id, created, &root), id],
    )?;
    adjust(db, &root, 1)?;
    Ok(id)
}

pub fn ensure_prime_import_schema(db: &Connection) -> Result<()> {
    db.execute_batch(PRIME_IMPORT_SCHEMA)?;
    Ok(())
}

fn check_prime_source(db: &Connection, source: &str, fingerprint: &Key) -> Result<()> {
    let found: Option<Key> = db
        .query_row(
            "SELECT fingerprint FROM prime_import_sources WHERE source=?",
            [source],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(found) = found {
        ensure!(
            found == *fingerprint,
            "Prime Backup source changed since import began"
        );
    }
    Ok(())
}

pub fn prime_import_status(
    db: &Connection,
    source: &str,
    fingerprint: &Key,
    source_id: i64,
    source_created: i64,
) -> Result<Option<i64>> {
    ensure_prime_import_schema(db)?;
    check_prime_source(db, source, fingerprint)?;
    let known_source: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM prime_import_sources WHERE source=?)",
        [source],
        |r| r.get(0),
    )?;
    if !known_source {
        let has_snapshots: bool =
            db.query_row("SELECT EXISTS(SELECT 1 FROM snapshots)", [], |r| r.get(0))?;
        let has_other_sources: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM prime_import_sources)",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            !has_snapshots && !has_other_sources,
            "Prime Backup import must start in an empty repository"
        );
    }
    let row: Option<(i64, Option<i64>)> = db
        .query_row(
            "SELECT source_created,snapshot FROM prime_imports WHERE source=? AND source_id=?",
            params![source, source_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((created, snapshot_id)) = row else {
        return Ok(None);
    };
    ensure!(
        created == source_created,
        "Prime Backup metadata changed for source backup {source_id}"
    );
    let snapshot_id = snapshot_id
        .context("mapped Prime Backup snapshot was deleted; resume into a new repository")?;
    snapshot(db, snapshot_id)?;
    Ok(Some(snapshot_id))
}

pub fn record_prime_import(
    db: &Connection,
    source: &str,
    fingerprint: &Key,
    source_id: i64,
    source_created: i64,
    snapshot_id: i64,
) -> Result<()> {
    ensure_prime_import_schema(db)?;
    check_prime_source(db, source, fingerprint)?;
    db.execute(
        "INSERT INTO prime_import_sources(source,fingerprint) VALUES(?,?) ON CONFLICT(source) DO NOTHING",
        params![source, fingerprint],
    )?;
    check_prime_source(db, source, fingerprint)?;
    let latest_imported_source_id: Option<i64> = db.query_row(
        "SELECT max(source_id) FROM prime_imports WHERE source=?",
        [source],
        |r| r.get(0),
    )?;
    if let Some(latest) = latest_imported_source_id {
        ensure!(
            source_id > latest,
            "Prime Backup versions must be imported in ascending ID order"
        );
        let latest_snapshot: Option<i64> = db.query_row(
            "SELECT max(snapshot) FROM prime_imports WHERE source=?",
            [source],
            |r| r.get(0),
        )?;
        let previous_repository_latest: Option<i64> = db.query_row(
            "SELECT max(id) FROM snapshots WHERE id<?",
            [snapshot_id],
            |r| r.get(0),
        )?;
        let repository_latest: Option<i64> =
            db.query_row("SELECT max(id) FROM snapshots", [], |r| r.get(0))?;
        ensure!(
            latest_snapshot == previous_repository_latest && repository_latest == Some(snapshot_id),
            "another snapshot was committed after the Prime Backup import; stop writers and resume"
        );
    }
    db.execute(
        "INSERT INTO prime_imports(source,source_id,source_created,snapshot) VALUES(?,?,?,?)",
        params![source, source_id, source_created, snapshot_id],
    )?;
    Ok(())
}

pub fn checked_snapshot(id: i64, created: i64, root: Key, seal: Key) -> Result<Key> {
    ensure!(
        snapshot_seal(id, created, &root) == seal,
        "damaged snapshot {id}"
    );
    Ok(root)
}
pub fn snapshot(db: &Connection, id: i64) -> Result<Key> {
    let (ts, key, seal) = db
        .query_row(
            "SELECT created,root,seal FROM snapshots WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .context("snapshot not found")?;
    checked_snapshot(id, ts, key, seal)
}
