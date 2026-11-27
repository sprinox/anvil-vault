use crate::{
    codec::{BLOCK, Frame, Options},
    tree,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{collections::VecDeque, fs, path::Path, time::Duration};

pub type Key = [u8; 32];
const APP_ID: i32 = 0x41564c54;
const DB: &str = "vault.db";
pub const DEFAULT_CONFIG: &str = "# Anvil Vault v2\ncompression=zstd\npreprocess=exact-zlib\nworkers=auto\n# Optional backup budgets in MiB\n# memory_mib=4096\n# mca_cache_mib=512\n# Unix online backups: full (default), mtime, watch; see docs/SERVICE.md\n# unix_tracking=full\n";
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
const PRIME_IMPORT_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS prime_import_sources(source TEXT PRIMARY KEY, fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32)) STRICT, WITHOUT ROWID; CREATE TABLE IF NOT EXISTS prime_imports(source TEXT NOT NULL REFERENCES prime_import_sources(source), source_id INTEGER NOT NULL CHECK(source_id>0), source_created INTEGER NOT NULL, snapshot INTEGER UNIQUE REFERENCES snapshots(id), PRIMARY KEY(source,source_id)) STRICT, WITHOUT ROWID;";
pub fn init(path: &Path) -> Result<()> {
    fs::create_dir(path).context("init requires a new repository directory")?;
    fs::write(path.join("vault.conf"), DEFAULT_CONFIG)?;
    let mut db = Connection::open(path.join(DB))?;
    settings(&db)?;
    let tx = db.transaction()?;
    tx.pragma_update(None, "application_id", APP_ID)?;
    tx.pragma_update(None, "user_version", 2)?;
    tx.execute_batch(SCHEMA)?;
    install_metadata(&tx)?;
    tx.commit()?;
    Ok(())
}
fn settings(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON; PRAGMA temp_store=FILE; PRAGMA cache_size=-4096; PRAGMA temp.cache_size=-1024; PRAGMA mmap_size=0; PRAGMA cell_size_check=ON;")?;
    Ok(())
}
pub fn open(root: &Path) -> Result<Connection> {
    let mut db = Connection::open_with_flags(root.join(DB), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    settings(&db)?;
    let app: i32 = db.query_one("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i32 = db.query_one("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        app == APP_ID && matches!(version, 1 | 2),
        "unsupported repository format"
    );
    let journal: String = db.query_one("PRAGMA journal_mode", [], |r| r.get(0))?;
    ensure!(journal == "delete", "unexpected journal mode");
    migrate_snapshot_metadata(&mut db)?;
    Ok(db)
}

fn has_metadata(db: &Connection) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM pragma_table_info('snapshots') WHERE name='metadata_seal'")?
        .exists([])?)
}
fn install_metadata(db: &Connection) -> Result<()> {
    db.execute_batch("ALTER TABLE snapshots ADD COLUMN kind TEXT NOT NULL DEFAULT 'legacy' CHECK(kind IN ('automatic','manual','rollback-protection','imported','legacy'));
        ALTER TABLE snapshots ADD COLUMN note TEXT NOT NULL DEFAULT '';
        ALTER TABLE snapshots ADD COLUMN metadata_seal BLOB NOT NULL DEFAULT x'';
        CREATE TRIGGER require_snapshot_metadata BEFORE INSERT ON snapshots WHEN NEW.kind='legacy'
        BEGIN SELECT RAISE(ABORT,'upgrade writer to publish snapshot metadata'); END;")?;
    Ok(())
}
fn migrate_snapshot_metadata(db: &mut Connection) -> Result<()> {
    if has_metadata(db)? {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if has_metadata(&tx)? {
        return Ok(());
    } // A concurrent opener completed migration.
    install_metadata(&tx)?;
    let has_table = |name| {
        tx.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?")?
            .exists([name])
    };
    if has_table("prime_imports")? {
        tx.execute_batch(
            "UPDATE snapshots SET kind='imported' WHERE id IN (SELECT snapshot FROM prime_imports)",
        )?;
    }
    if has_table("service_receipts")? {
        tx.execute_batch("UPDATE snapshots SET kind='rollback-protection' WHERE id IN (SELECT CAST(result AS INTEGER) FROM service_receipts WHERE request LIKE '%:protection')")?;
    }
    // Check the original content seal before binding any new metadata to an old row.
    let mut cursor = 0i64;
    loop {
        let next = tx
            .prepare_cached(
                "SELECT id,created,root,seal,kind FROM snapshots WHERE id>? ORDER BY id LIMIT 1",
            )?
            .query_row([cursor], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, Key>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .optional()?;
        let Some((id, created, root, old_seal, kind)) = next else {
            break;
        };
        ensure!(
            old_seal == snapshot_seal(id, created, &root),
            "damaged snapshot {id}"
        );
        let metadata = SnapshotMetadata::new(SnapshotKind::parse(&kind)?, "")?;
        tx.prepare_cached("UPDATE snapshots SET metadata_seal=? WHERE id=?")?
            .execute(params![metadata_seal(id, created, &root, &metadata), id])?;
        cursor = id;
    }
    tx.commit()?;
    Ok(())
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
    let (kind, size, frame, _) = stored_sealed(db, key)?;
    Ok((kind, size, frame))
}
pub(crate) fn stored_sealed(db: &Connection, key: &Key) -> Result<(u8, usize, Frame, Key)> {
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
    Ok((kind, size, frame, seal))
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
    layers: Vec<Layer>,
}
struct Layer {
    key: Key,
    kind: u8,
    size: usize,
    frame: Frame,
    seal: Key,
}

fn replay_deltas(layers: impl Iterator<Item = Layer>, mut raw: Vec<u8>) -> Result<Vec<u8>> {
    for layer in layers {
        raw = layer.frame.apply_delta(&raw, layer.size)?;
        ensure!(
            digest(layer.kind, &raw) == layer.key,
            "delta checksum mismatch"
        );
    }
    Ok(raw)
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
        self.layers[0].frame.is_region()
    }
    pub fn read(db: &Connection, mut key: Key) -> Result<Self> {
        let mut layers = Vec::new();
        let mut expected_region = None;
        loop {
            let (kind, size, frame, seal) = stored_sealed(db, &key)?;
            let base = frame.base()?;
            ensure!(!frame.is_region() || kind == tree::DATA, "region manifest");
            if let Some(region) = expected_region {
                ensure!(
                    kind == tree::DATA && region == frame.is_region() && (region || base.is_none()),
                    "invalid delta anchor"
                );
            }
            expected_region = Some(frame.is_region());
            layers.push(Layer {
                key,
                kind,
                size,
                frame,
                seal,
            });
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
                .map(|layer| layer.frame.bytes.len())
                .sum::<usize>()
                <= MAX_PARENT_BYTES
    }
    pub fn decode(self) -> Result<(u8, Vec<u8>, Option<Key>)> {
        let dependency = self.layers.get(1).map(|l| l.key);
        let mut layers = self.layers.into_iter().rev();
        let anchor = layers.next().context("empty decode job")?;
        let raw = decode_full(&anchor.key, anchor.kind, anchor.size, anchor.frame)?;
        Ok((anchor.kind, replay_deltas(layers, raw)?, dependency))
    }
}

/// A second copy of a decoded region may be available in the offline source.
/// Each receipt identifies the entire previously decoded chain of sealed frames.
pub trait ParentSource: Sync {
    fn receipt(&self, key: &Key) -> Option<&std::sync::OnceLock<Key>>;
    fn read(&self, key: &Key, size: usize) -> Result<Vec<u8>>;
}

/// Successive snapshots can revisit the same region across transactions. A reusable prefix must
/// match every freshly authenticated frame seal, from its anchor to its tip.
#[derive(Default)]
pub struct RegionParents {
    resident_only: bool,
    resident_budget: usize,
    resident: std::sync::Mutex<ResidentRegions>,
    entries: std::sync::Mutex<ParentEntries>,
}
// Retain only raw inputs encoded by this invocation. To reuse one, the stored
// frame and every ancestor must still carry the same verified seals.
#[derive(Default)]
struct ResidentRegions {
    hits: u64,
    entries: std::collections::HashMap<Key, (Vec<Key>, std::sync::Arc<Vec<u8>>)>,
    order: VecDeque<Key>,
    used: usize,
    peak: usize,
}
impl ResidentRegions {
    fn evict_oldest(&mut self) {
        let key = self.order.pop_front().unwrap();
        self.used -= self.entries.remove(&key).unwrap().1.capacity();
    }
}
#[derive(Default)]
struct ParentEntries {
    used: usize,
    entries: VecDeque<(Vec<Key>, std::sync::Arc<Vec<u8>>)>,
}
impl RegionParents {
    const BUDGET: usize = 64 << 20;

    pub fn with_region_budget(bytes: usize) -> Self {
        Self {
            resident_budget: bytes,
            ..Self::default()
        }
    }

    pub fn for_service() -> Self {
        Self {
            resident_only: true,
            ..Self::default()
        }
    }

    pub fn resize(&mut self, budget: usize) {
        self.resident_budget = budget;
        let raw = self.resident.get_mut().unwrap();
        while raw.used > budget {
            raw.evict_oldest();
        }
    }

    pub fn resident_stats(&self) -> (usize, u64) {
        let raw = self.resident.lock().unwrap();
        (raw.used, raw.hits)
    }

    pub fn resident_peak(&self) -> usize {
        self.resident.lock().unwrap().peak
    }

    pub fn encode_region(
        &self,
        key: Key,
        raw: Vec<u8>,
        base: Option<(Key, DecodeJob)>,
        cfg: Options,
        source: Option<&dyn ParentSource>,
    ) -> Result<Frame> {
        let keep = raw.capacity() <= self.resident_budget;
        let mut ancestors = Vec::new();
        let base = match base {
            Some((k, job)) => {
                let _t = crate::metrics::time(&crate::metrics::PARENT_DECODE_US);
                if keep {
                    ancestors.extend(job.layers.iter().map(|l| l.seal));
                }
                Some((k, self.decode(job, source)?))
            }
            None => None,
        };
        let frame = Frame::region(&raw, cfg, base.as_ref().map(|(k, b)| (*k, b.as_slice())))?;
        if keep {
            if !Frame::delta_tag(frame.tag) {
                ancestors.clear();
            }
            ancestors.insert(0, frame_seal(&key, raw.len(), &frame));
            let mut cache = self.resident.lock().unwrap();
            if !cache.entries.contains_key(&key) {
                let cost = raw.capacity();
                while cost > self.resident_budget - cache.used {
                    cache.evict_oldest();
                }
                cache.used += cost;
                cache.peak = cache.peak.max(cache.used);
                cache.order.push_back(key);
                cache
                    .entries
                    .insert(key, (ancestors, std::sync::Arc::new(raw)));
            }
        }
        Ok(frame)
    }

    pub fn decode(
        &self,
        mut job: DecodeJob,
        source: Option<&dyn ParentSource>,
    ) -> Result<std::sync::Arc<Vec<u8>>> {
        use std::sync::Arc;
        // Deepest first, so a cached ancestor is a suffix.
        let seals: Vec<_> = job.layers.iter().map(|l| l.seal).collect();
        if self.resident_budget > 0 {
            let mut cache = self.resident.lock().unwrap();
            if let Some((expected, raw)) = cache.entries.get(&job.layers[0].key)
                && expected == &seals
            {
                crate::metrics::add(&crate::metrics::PARENT_RAM_HITS, 1);
                crate::metrics::add(&crate::metrics::PARENT_CACHED_LAYERS, seals.len() as u64);
                let raw = raw.clone();
                cache.hits += 1;
                return Ok(raw);
            }
        }
        if self.resident_only {
            return Ok(Arc::new(job.decode()?.1));
        }
        let receipt = source.and_then(|src| src.receipt(&job.layers[0].key));
        if let Some(source) = source
            && let Some(tip_receipt) = receipt
        {
            // On a loose-blob import keep only proof of successful decode in RAM.
            // A changed frame (even one re-sealed under its old key) invalidates it.
            let chain_id = |seals: &[Key]| *blake3::hash(seals.as_flattened()).as_bytes();
            let prefix = job.layers.iter().enumerate().find(|(i, layer)| {
                source
                    .receipt(&layer.key)
                    .and_then(|r| r.get())
                    .is_some_and(|proof| *proof == chain_id(&seals[*i..]))
            });
            let raw = if let Some((i, layer)) = prefix {
                let raw = source.read(&layer.key, layer.size)?;
                ensure!(
                    raw.len() == layer.size && digest(tree::DATA, &raw) == layer.key,
                    "Prime region parent content mismatch"
                );
                let depth = seals.len() - i;
                job.layers.truncate(i);
                let raw = replay_deltas(job.layers.into_iter().rev(), raw)?;
                crate::metrics::add(&crate::metrics::PARENT_CACHED_LAYERS, depth as u64);
                raw
            } else {
                job.decode()?.1
            };
            let _ = tip_receipt.set(chain_id(&seals));
            return Ok(Arc::new(raw));
        }
        let previous = {
            let mut cache = self.entries.lock().expect("import parent cache poisoned");
            let best = cache
                .entries
                .iter()
                .enumerate()
                .filter(|(_, (prefix, _))| seals.ends_with(prefix))
                .max_by_key(|(_, (prefix, _))| prefix.len())
                .map(|(i, _)| i);
            best.map(|i| {
                let (prefix, raw) = cache.entries.remove(i).unwrap();
                cache.used -= raw.capacity();
                (prefix.len(), raw)
            })
        };
        let raw = if let Some((depth, raw)) = previous {
            crate::metrics::add(&crate::metrics::PARENT_CACHED_LAYERS, depth as u64);
            job.layers.truncate(job.layers.len() - depth);
            if job.layers.is_empty() {
                raw
            } else {
                // Only one worker owns a removed cache entry in the common case.
                Arc::new(replay_deltas(
                    job.layers.into_iter().rev(),
                    Arc::unwrap_or_clone(raw),
                )?)
            }
        } else {
            Arc::new(job.decode()?.1)
        };
        let cost = raw.capacity();
        if cost <= Self::BUDGET {
            let mut cache = self.entries.lock().expect("import parent cache poisoned");
            while cache.used + cost > Self::BUDGET || cache.entries.len() >= 512 {
                cache.used -= cache.entries.pop_front().unwrap().1.capacity();
            }
            cache.used += cost;
            cache.entries.push_back((seals, raw.clone()));
        }
        Ok(raw)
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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotKind {
    Automatic,
    Manual,
    RollbackProtection,
    Imported,
    Legacy,
}

impl SnapshotKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Manual => "manual",
            Self::RollbackProtection => "rollback-protection",
            Self::Legacy => "legacy",
            Self::Imported => "imported",
        }
    }

    pub fn trigger(value: &str) -> Result<Self> {
        match value {
            "automatic" => Ok(Self::Automatic),
            "manual" => Ok(Self::Manual),
            _ => anyhow::bail!("backup type must be manual or automatic"),
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "automatic" => Ok(Self::Automatic),
            "manual" => Ok(Self::Manual),
            "rollback-protection" => Ok(Self::RollbackProtection),
            "legacy" => Ok(Self::Legacy),
            "imported" => Ok(Self::Imported),
            _ => anyhow::bail!("invalid snapshot type"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotMetadata {
    pub kind: SnapshotKind,
    pub note: String,
}

impl SnapshotMetadata {
    pub fn new(kind: SnapshotKind, note: impl Into<String>) -> Result<Self> {
        let note = note.into();
        ensure!(note.len() <= 4096, "snapshot note exceeds 4096 UTF-8 bytes");
        Ok(Self { kind, note })
    }

    pub fn manual() -> Self {
        Self {
            kind: SnapshotKind::Manual,
            note: String::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotInfo {
    pub id: i64,
    pub created: i64,
    pub root: Key,
    pub metadata: SnapshotMetadata,
}

impl SnapshotInfo {
    pub fn record(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}",
            self.id,
            self.created,
            self.metadata.kind.as_str(),
            crate::hex_encode(self.metadata.note.as_bytes())
        )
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
fn metadata_seal(id: i64, time: i64, root: &Key, metadata: &SnapshotMetadata) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"AV1:snapshot-metadata");
    h.update(&id.to_le_bytes());
    h.update(&time.to_le_bytes());
    h.update(root);
    h.update(metadata.kind.as_str().as_bytes());
    h.update(&[0]);
    h.update(metadata.note.as_bytes());
    *h.finalize().as_bytes()
}
#[cfg(test)]
pub fn publish(db: &Connection, root: Key) -> Result<i64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    publish_at_with_metadata(db, root, now, &SnapshotMetadata::manual())
}
pub fn publish_at_with_metadata(
    db: &Connection,
    root: Key,
    created: i64,
    metadata: &SnapshotMetadata,
) -> Result<i64> {
    ensure!(
        metadata.note.len() <= 4096,
        "snapshot note exceeds 4096 UTF-8 bytes"
    );
    db.execute(
        "INSERT INTO snapshots(created,root,seal,kind,note,metadata_seal) VALUES(?,?,x'',?,?,x'')",
        params![created, root, metadata.kind.as_str(), metadata.note],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "UPDATE snapshots SET seal=?,metadata_seal=? WHERE id=?",
        params![
            snapshot_seal(id, created, &root),
            metadata_seal(id, created, &root, metadata),
            id
        ],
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

/// Read columns id, created, root, seal, kind, note, metadata_seal in this order.
pub fn checked_snapshot(row: &rusqlite::Row<'_>) -> Result<SnapshotInfo> {
    let (id, created, root) = (row.get(0)?, row.get(1)?, row.get(2)?);
    ensure!(
        snapshot_seal(id, created, &root) == row.get::<_, Key>(3)?,
        "damaged snapshot {id}"
    );
    let metadata = SnapshotMetadata::new(
        SnapshotKind::parse(row.get_ref(4)?.as_str()?)?,
        row.get::<_, String>(5)?,
    )?;
    ensure!(
        metadata_seal(id, created, &root, &metadata) == row.get::<_, Key>(6)?,
        "damaged snapshot metadata {id}"
    );
    Ok(SnapshotInfo {
        id,
        created,
        root,
        metadata,
    })
}
pub fn snapshot_info(db: &Connection, id: i64) -> Result<SnapshotInfo> {
    let mut stmt = db.prepare_cached(
        "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots WHERE id=?",
    )?;
    let mut rows = stmt.query([id])?;
    checked_snapshot(rows.next()?.context("snapshot not found")?)
}
pub fn snapshot(db: &Connection, id: i64) -> Result<Key> {
    Ok(snapshot_info(db, id)?.root)
}

#[cfg(test)]
mod region_parent_tests {
    use super::*;

    #[test]
    fn resident_raw_is_bounded_and_bound_to_the_entire_stored_chain() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("vault");
        init(&repo)?;
        let db = open(&repo)?;
        let raw = vec![0; 8192];
        let mut cache = RegionParents::for_service();
        cache.resize(raw.len());
        let anchor = digest(tree::DATA, &raw);
        let frame = cache.encode_region(anchor, raw.clone(), None, Options::default(), None)?;
        insert(&db, anchor, tree::DATA, raw.len(), frame)?;
        let parent = DecodeJob::read_for_extension(&db, anchor)?.unwrap();
        let mut updated = raw.clone();
        updated[4096] = 42;
        let tip = digest(tree::DATA, &updated);
        let frame = cache.encode_region(
            tip,
            updated.clone(),
            Some((anchor, parent)),
            Options::default(),
            None,
        )?;
        assert_eq!(frame.base()?, Some(anchor));
        insert(&db, tip, tree::DATA, updated.len(), frame)?;
        assert_eq!(cache.resident_peak(), raw.len());
        let retained = {
            let state = cache.resident.lock().unwrap();
            assert!(!state.entries.contains_key(&anchor));
            state.entries[&tip].1.clone()
        };
        let load_tip = || cache.decode(DecodeJob::read_for_extension(&db, tip)?.unwrap(), None);
        assert!(std::sync::Arc::ptr_eq(&load_tip()?, &retained));
        // Even with a valid tip seal, a rewritten ancestor forces full validation.
        let bad = Frame {
            tag: 13,
            inner: updated.len(),
            bytes: updated,
        };
        db.execute("UPDATE frames SET codec=?,inner_size=?,data=?,seal=? WHERE id=(SELECT id FROM objects WHERE key=?)",
            params![bad.tag,bad.inner,bad.bytes,frame_seal(&anchor,raw.len(),&bad),anchor])?;
        assert!(
            load_tip()
                .unwrap_err()
                .to_string()
                .contains("object checksum mismatch")
        );
        assert_eq!(cache.resident_stats(), (raw.len(), 2));
        cache.resize(0);
        assert_eq!(cache.resident_stats(), (0, 2));
        Ok(())
    }

    #[test]
    fn cached_tip_requires_same_authenticated_ancestors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("vault");
        init(&repo)?;
        let db = open(&repo)?;
        let old = vec![0; 8192];
        let mut new = old.clone();
        new[4096] = 42;
        let anchor = digest(tree::DATA, &old);
        let tip = digest(tree::DATA, &new);
        let literal = Frame {
            tag: 13,
            inner: old.len(),
            bytes: old.clone(),
        };
        insert(&db, anchor, tree::DATA, old.len(), literal)?;
        let delta = Frame::region(&new, Options::default(), Some((anchor, &old)))?;
        assert_eq!(delta.base()?, Some(anchor));
        insert(&db, tip, tree::DATA, new.len(), delta)?;
        let cache = RegionParents::default();
        let load = |key| cache.decode(DecodeJob::read_for_extension(&db, key)?.unwrap(), None);
        assert_eq!(load(anchor)?.as_slice(), old);
        let first = load(tip)?;
        assert_eq!(first.as_slice(), new);
        assert!(std::sync::Arc::ptr_eq(&first, &load(tip)?));

        // A re-sealed but incorrect anchor keeps the same object key and tip seal.
        // A cache indexed by tip alone would mask the bad decoded object here.
        let bad = Frame {
            tag: 13,
            inner: old.len(),
            bytes: new,
        };
        db.execute(
            "UPDATE frames SET data=?,seal=? WHERE id=(SELECT id FROM objects WHERE key=?)",
            params![bad.bytes, frame_seal(&anchor, old.len(), &bad), anchor],
        )?;
        assert!(
            load(tip)
                .unwrap_err()
                .to_string()
                .contains("object checksum mismatch")
        );
        Ok(())
    }
}
