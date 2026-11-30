mod blob_reader;
mod checkpoint;
mod fileset;
use blob_reader::{ChunkCache, PackStream};
use fileset::{effective_files, path_parts};

use crate::{
    backup,
    codec::Options,
    hex_encode as hex,
    store::{self, Key},
    tree::{self, Builder, DIR},
};
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use lz4_flex::frame::FrameDecoder;
use lzma_rust2::XzReader;
use md5::Md5;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use xxhash_rust::xxh3::Xxh3;

const DB_NAME: &str = "prime_backup.db";
const REGULAR: i64 = 0o100000;
const DIRECTORY: i64 = 0o040000;
const FILE_TYPE_MASK: i64 = 0o170000;

#[derive(Clone)]
struct Blob {
    storage: i64,
    hash: Vec<u8>,
    compression: String,
    raw_size: u64,
    stored_size: u64,
}

#[derive(Clone)]
struct FileEntry {
    path: String,
    role: i64,
    kind: i64,
    blob: Option<Blob>,
}

#[derive(Clone)]
struct Chunk {
    offset: u64,
    hash: Vec<u8>,
    compression: String,
    raw_size: u64,
    stored_size: u64,
    pack_id: i64,
    pack_offset: u64,
}

#[derive(Default)]
struct ReadStats {
    pack_file_opens: u64,
    region_batch_peak: usize,
    source_storage_bytes_read: u64,
    raw_bytes_decoded: u64,
    blob_cache_hits: u64,
    chunk_cache_hits: u64,
    unique_blobs_decoded: u64,
    unique_chunks_decoded: u64,
}

#[derive(Serialize)]
pub(crate) struct ImportEvent {
    index: usize,
    total: usize,
    source_id: i64,
    source_created: i64,
    snapshot_id: Option<i64>,
    status: &'static str,
    reachable_content_reverified: bool,
    file_count: Option<u64>,
    directory_count_including_root: Option<u64>,
    logical_bytes: Option<u64>,
    source_storage_bytes_read: Option<u64>,
    raw_bytes_decoded: Option<u64>,
    blob_cache_hits: Option<u64>,
    chunk_cache_hits: Option<u64>,
    unique_blobs_decoded: Option<u64>,
    unique_chunks_decoded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding_profile: Option<BTreeMap<&'static str, u64>>,
    processing_seconds: f64,
}

#[expect(
    clippy::large_enum_variant,
    reason = "keep streaming checksums inline without allocating per blob or chunk"
)]
enum PrimeHasher {
    Blake3(blake3::Hasher),
    Md5(Md5),
    Sha256(Sha256),
    Xxh128(Xxh3),
}

impl PrimeHasher {
    fn output_size(method: &str) -> Result<usize> {
        match method {
            "blake3" | "sha256" => Ok(32),
            "md5" | "xxh128" => Ok(16),
            _ => bail!("unsupported Prime Backup hash method: {method}"),
        }
    }

    fn new(method: &str) -> Result<Self> {
        match method {
            "blake3" => Ok(Self::Blake3(blake3::Hasher::new())),
            "md5" => Ok(Self::Md5(Md5::new())),
            "sha256" => Ok(Self::Sha256(Sha256::new())),
            "xxh128" => Ok(Self::Xxh128(Xxh3::new())),
            _ => bail!("unsupported Prime Backup hash method: {method}"),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Blake3(hash) => {
                hash.update(bytes);
            }
            Self::Md5(hash) => {
                hash.update(bytes);
            }
            Self::Sha256(hash) => {
                hash.update(bytes);
            }
            Self::Xxh128(hash) => {
                hash.update(bytes);
            }
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Self::Blake3(hash) => hash.finalize().as_bytes().to_vec(),
            Self::Md5(hash) => hash.finalize().to_vec(),
            Self::Sha256(hash) => hash.finalize().to_vec(),
            Self::Xxh128(hash) => hash.digest128().to_be_bytes().to_vec(),
        }
    }
}

struct VerifyingReader<R> {
    inner: R,
    hasher: PrimeHasher,
    expected_hash: Vec<u8>,
    expected_size: u64,
    read_size: u64,
}

impl<R: Read> VerifyingReader<R> {
    fn new(inner: R, method: &str, hash: Vec<u8>, size: u64) -> Result<Self> {
        Ok(Self {
            inner,
            hasher: PrimeHasher::new(method)?,
            expected_hash: hash,
            expected_size: size,
            read_size: 0,
        })
    }

    fn finish(mut self) -> Result<()> {
        let mut extra = [0; 1];
        ensure!(
            self.read(&mut extra)? == 0,
            "Prime blob contains trailing raw data"
        );
        ensure!(
            self.read_size == self.expected_size,
            "Prime blob raw size mismatch: expected {}, got {}",
            self.expected_size,
            self.read_size
        );
        ensure!(
            self.hasher.finish() == self.expected_hash,
            "Prime blob content hash mismatch"
        );
        Ok(())
    }
}

impl<R: Read> Read for VerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.read_size = self.read_size.saturating_add(count as u64);
        if self.read_size > self.expected_size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Prime payload exceeds declared size",
            ));
        }
        self.hasher.update(&buf[..count]);
        Ok(count)
    }
}

fn decompressor<'a, R: Read + 'a>(method: &str, reader: R) -> Result<Box<dyn Read + 'a>> {
    match method {
        "plain" => Ok(Box::new(reader)),
        "gzip" => Ok(Box::new(GzDecoder::new(reader))),
        "lzma" => Ok(Box::new(XzReader::new(reader, false))),
        "zstd" => Ok(Box::new(zstd::stream::read::Decoder::new(reader)?)),
        "lz4" => Ok(Box::new(FrameDecoder::new(reader))),
        _ => bail!("unsupported Prime Backup compression method: {method}"),
    }
}

fn check_sidecars(db: &Path) -> Result<()> {
    for suffix in ["-wal", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{}", db.display(), suffix));
        ensure!(
            !sidecar.exists(),
            "Prime Backup SQLite sidecar exists: {}; stop Prime Backup and close/checkpoint the database",
            sidecar.display()
        );
    }
    Ok(())
}

fn database_fingerprint(db: &Path) -> Result<Key> {
    let mut hash = Sha256::new();
    hash.update(b"Anvil Vault Prime Backup source DB v4\0");
    let mut file = File::open(db)?;
    let mut buffer = vec![0; 4 << 20];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hash.finalize().into())
}

fn source_database(root: &Path, expected_fingerprint: Key) -> Result<(Connection, String)> {
    let db_path = root.join(DB_NAME);
    ensure!(
        db_path.is_file(),
        "Prime Backup database not found: {}",
        db_path.display()
    );
    check_sidecars(&db_path)?;
    ensure!(
        database_fingerprint(&db_path)? == expected_fingerprint,
        "Prime Backup source database changed after preflight"
    );

    let db = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    db.execute_batch("PRAGMA query_only=ON; BEGIN DEFERRED")?;
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(
        integrity == "ok",
        "Prime Backup database integrity check failed: {integrity}"
    );
    let (magic, version, hash_method): (i64, i64, String) = db.query_row(
        "SELECT magic,version,hash_method FROM db_meta WHERE magic=0",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    ensure!(
        magic == 0 && version == 4,
        "Prime Backup schema v4 is required"
    );
    PrimeHasher::new(&hash_method)?;
    Ok((db, hash_method))
}

fn checked_size(size: i64, what: &str) -> Result<u64> {
    u64::try_from(size).with_context(|| format!("invalid negative {what}: {size}"))
}

fn blob_path(root: &Path, hash: &[u8]) -> PathBuf {
    let value = hex(hash);
    root.join("blobs").join(&value[..2]).join(value)
}

fn pack_path(root: &Path, pack_id: i64) -> PathBuf {
    let hash = Sha256::digest(format!("PBPK_{pack_id}").as_bytes());
    let value = hex(&hash);
    root.join("packs").join(&value[..2]).join(value)
}

#[derive(Clone, Copy)]
struct PrimeSource<'a> {
    db: &'a Connection,
    root: &'a Path,
    hash_method: &'a str,
}

// Loose Prime blobs already contain the exact original region. A bounded index
// links them to Vault object keys, with a decode receipt filled by the workers.
struct LooseParents<'a> {
    root: &'a Path,
    hash_method: &'a str,
    entries: HashMap<Key, (Blob, OnceLock<Key>)>,
    order: VecDeque<Key>,
    stored_bytes: AtomicU64,
    raw_bytes: AtomicU64,
}
impl<'a> LooseParents<'a> {
    fn new(root: &'a Path, hash_method: &'a str) -> Self {
        Self {
            root,
            hash_method,
            entries: HashMap::new(),
            order: VecDeque::new(),
            stored_bytes: AtomicU64::new(0),
            raw_bytes: AtomicU64::new(0),
        }
    }
    fn register(&mut self, key: Key, blob: &Blob) {
        if blob.storage != 1 || self.entries.contains_key(&key) {
            return;
        }
        if self.order.len() == 16_384 {
            self.entries.remove(&self.order.pop_front().unwrap());
        }
        self.order.push_back(key);
        self.entries.insert(key, (blob.clone(), OnceLock::new()));
    }
}
impl store::ParentSource for LooseParents<'_> {
    fn receipt(&self, key: &Key) -> Option<&OnceLock<Key>> {
        self.entries.get(key).map(|entry| &entry.1)
    }
    fn read(&self, key: &Key, size: usize) -> Result<Vec<u8>> {
        let (blob, _) = self
            .entries
            .get(key)
            .context("missing Prime parent binding")?;
        ensure!(
            size <= crate::region::MAX_REGION && size as u64 == blob.raw_size,
            "Prime region parent size mismatch"
        );
        let mut reader = loose_blob_reader(self.root, self.hash_method, blob)?;
        let mut raw = vec![0; size];
        reader.read_exact(&mut raw)?;
        reader.finish()?;
        self.stored_bytes
            .fetch_add(blob.stored_size, Ordering::Relaxed);
        self.raw_bytes.fetch_add(blob.raw_size, Ordering::Relaxed);
        Ok(raw)
    }
}

fn loose_blob_reader(
    root: &Path,
    method: &str,
    blob: &Blob,
) -> Result<VerifyingReader<Box<dyn Read>>> {
    let path = blob_path(root, &blob.hash);
    let file =
        File::open(&path).with_context(|| format!("Prime blob missing: {}", path.display()))?;
    ensure!(
        file.metadata()?.len() == blob.stored_size,
        "Prime blob stored size mismatch"
    );
    VerifyingReader::new(
        decompressor(&blob.compression, file)?,
        method,
        blob.hash.clone(),
        blob.raw_size,
    )
}

struct ImportWriter<'a> {
    db: &'a Connection,
    prime: PrimeSource<'a>,
    chunks: &'a mut ChunkCache,
}

impl ImportWriter<'_> {
    fn file(
        &mut self,
        blob: &Blob,
        path: &str,
        cfg: Options,
        stats: &mut ReadStats,
        pending: &mut backup::RegionQueue<'_, '_>,
    ) -> Result<Key> {
        let native: PathBuf = Path::new(path).components().collect();
        let rel = native.to_str().context("invalid Prime path")?;
        let whole = backup::region_eligible(&native, blob.raw_size, cfg);
        let cached: Option<(u64, Key)> = self
            .db
            .prepare_cached("SELECT size,node FROM temp.pb_files WHERE hash=? AND whole=?")?
            .query_row(params![blob.hash, whole], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((size, key)) = cached {
            ensure!(size == blob.raw_size, "cached Prime blob size changed");
            stats.blob_cache_hits += 1;
            return Ok(key);
        }
        ensure!(
            blob.hash.len() == PrimeHasher::output_size(self.prime.hash_method)?,
            "invalid Prime blob hash length"
        );
        let open = crate::metrics::time(&crate::metrics::PB_INPUT_US);
        let mut input: VerifyingReader<Box<dyn Read + '_>> = match blob.storage {
            1 => {
                stats.source_storage_bytes_read += blob.stored_size;
                stats.raw_bytes_decoded += blob.raw_size;
                stats.unique_blobs_decoded += 1;
                loose_blob_reader(self.prime.root, self.prime.hash_method, blob)?
            }
            2 => VerifyingReader::new(
                Box::new(PackStream::new(self.prime, blob, self.chunks, stats)?) as Box<dyn Read>,
                self.prime.hash_method,
                blob.hash.clone(),
                blob.raw_size,
            )?,
            method => bail!("unsupported Prime blob storage method {method}"),
        };
        drop(open);
        let key = if whole {
            let mut raw = vec![0; blob.raw_size as usize];
            let t = crate::metrics::time(&crate::metrics::PB_INPUT_US);
            input.read_exact(&mut raw)?;
            input.finish()?;
            drop(t);
            backup::region_bytes(self.db, raw, &native, rel, pending)?
        } else {
            let key = backup::blocks(
                self.db,
                TimedInput(&mut input),
                &native,
                rel,
                blob.raw_size,
                pending.block_options(),
            )?;
            let _t = crate::metrics::time(&crate::metrics::PB_INPUT_US);
            input.finish()?;
            key
        };
        self.db
            .prepare_cached("INSERT INTO temp.pb_files VALUES(?,?,?,?)")?
            .execute(params![blob.hash, whole, blob.raw_size, key])?;
        Ok(key)
    }
}

struct TimedInput<'a>(&'a mut dyn Read);
impl Read for TimedInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let _t = crate::metrics::time(&crate::metrics::PB_INPUT_US);
        self.0.read(buf)
    }
}

fn build_tree(
    db: &Connection,
    writer: &mut ImportWriter<'_>,
    parents: &store::RegionParents,
    loose: &mut LooseParents<'_>,
    files: BTreeMap<String, FileEntry>,
    cfg: Options,
    stats: &mut ReadStats,
) -> Result<(Key, u64, u64, u64)> {
    let file_count = files.values().filter(|file| file.kind == REGULAR).count() as u64;
    let logical_bytes = files.values().try_fold(0u64, |sum, file| {
        sum.checked_add(file.blob.as_ref().map_or(0, |blob| blob.raw_size))
            .context("Prime backup logical size overflow")
    })?;
    let mut directories = BTreeSet::from([String::new()]);
    let mut file_nodes = BTreeMap::new();

    std::thread::scope(|scope| -> Result<()> {
        let mut pending = backup::RegionQueue::new(scope, cfg, Some(parents), Some(loose));
        for (path, file) in &files {
            let parts = path_parts(path)?;
            // PB 允许隐式父目录，不能只对显式目录记录计数。
            crate::tree::check_dir_depth(parts.len() - usize::from(file.kind != DIRECTORY))
                .with_context(|| format!("Prime path {path:?}"))?;
            for n in 1..parts.len() {
                directories.insert(parts[..n].join("/"));
            }
            if file.kind == DIRECTORY {
                directories.insert(path.clone());
            } else {
                let blob = file.blob.as_ref().context("regular file blob missing")?;
                let node = writer
                    .file(blob, path, cfg, stats, &mut pending)
                    .with_context(|| format!("Prime file {path:?}"))?;
                stats.region_batch_peak = stats.region_batch_peak.max(pending.len());
                if pending.len() > 0 && pending.len() >= cfg.region_workers {
                    pending.flush(db)?;
                }
                file_nodes.insert(path.clone(), node);
            }
        }
        pending.flush(db)
    })?;
    // Advance bases only once the entire version is encoded; deletion and rollback are atomic.
    db.execute("DELETE FROM hints", [])?;
    for (path, node) in &file_nodes {
        let native: PathBuf = Path::new(path).components().collect();
        if native
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("mca"))
        {
            // 工作线程只借用上一版的绑定；全部结束后才切换下一版父链，无锁、无跨线程 seek。
            let blob = files[path].blob.as_ref().context("missing region blob")?;
            if backup::region_eligible(&native, blob.raw_size, cfg) {
                loose.register(*node, blob);
            }
            db.prepare_cached("INSERT INTO hints(path,root) VALUES(?,?)")?
                .execute(params![native.to_str(), node])?;
        }
    }
    drop(files); // 源文件表的路径、blob 元数据不再需要，先释放再建各层目录。
    for path in file_nodes.keys() {
        ensure!(
            !directories.contains(path),
            "Prime path is both file and directory: {path:?}"
        );
    }

    let mut children: BTreeMap<String, BTreeMap<String, Key>> = directories
        .iter()
        .map(|path| (path.clone(), BTreeMap::new()))
        .collect();
    for (path, key) in file_nodes {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        children
            .get_mut(parent)
            .context("Prime file parent directory is missing")?
            .insert(name.to_owned(), key);
    }

    let mut nested: Vec<_> = directories
        .into_iter()
        .filter(|path| !path.is_empty())
        .collect();
    nested.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
    let mut directory_count = 1u64;
    for path in nested {
        let mut builder = Builder::new(DIR, cfg);
        for (name, key) in children
            .remove(&path)
            .context("Prime directory node missing")?
        {
            builder.push(db, Some(&name), key)?;
        }
        let key = builder.finish(db)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        children
            .get_mut(parent)
            .context("Prime directory parent is missing")?
            .insert(name.to_owned(), key);
        directory_count += 1;
    }
    let mut root = Builder::new(DIR, cfg);
    for (name, key) in children.get("").context("Prime root directory missing")? {
        root.push(db, Some(name), *key)?;
    }
    Ok((root.finish(db)?, file_count, directory_count, logical_bytes))
}

struct PrimeVersion {
    id: i64,
    created: i64,
    base: i64,
    delta: i64,
    file_count: u64,
    logical_bytes: u64,
}
fn backups(db: &Connection) -> Result<Vec<PrimeVersion>> {
    let mut statement = db.prepare(
        "SELECT id,timestamp,timestamp_ns_part,fileset_id_base,fileset_id_delta,
                file_count,file_raw_size_sum FROM backup ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    let mut result = Vec::new();
    for row in rows {
        let (id, created, ns, base, delta, count, size) = row?;
        ensure!(
            id > 0 && (0..1_000_000_000).contains(&ns),
            "invalid Prime backup metadata for ID {id}"
        );
        result.push(PrimeVersion {
            id,
            created,
            base,
            delta,
            file_count: checked_size(count, "file count")?,
            logical_bytes: checked_size(size, "logical size")?,
        });
    }
    Ok(result)
}

pub fn run<F>(
    db: &mut Connection,
    repo: &Path,
    source_root: &Path,
    fingerprint: Key,
    cfg: Options,
    resources: crate::resources::WorkerBudget,
    mut emit: F,
) -> Result<()>
where
    F: FnMut(&ImportEvent) -> Result<()>,
{
    let repo = repo.canonicalize()?;
    let source_root = source_root.canonicalize()?;
    ensure!(
        !repo.starts_with(&source_root) && !source_root.starts_with(&repo),
        "Prime Backup source and Anvil repository must be disjoint"
    );
    let (source_db, hash_method) = source_database(&source_root, fingerprint)?;
    let backups = backups(&source_db)?;
    let total = backups.len();
    let mut progress = checkpoint::Progress::open(db, &repo, fingerprint, total)?;
    let already_published = progress.published;
    let has_comments = source_db
        .prepare("SELECT 1 FROM pragma_table_info('backup') WHERE name='comment'")?
        .exists([])?;
    db.execute_batch("CREATE TEMP TABLE IF NOT EXISTS prior(pos INTEGER PRIMARY KEY,key BLOB)")?;

    db.execute_batch("DROP TABLE IF EXISTS temp.pb_files; CREATE TEMP TABLE pb_files(hash BLOB,whole INTEGER,size INTEGER,node BLOB,PRIMARY KEY(hash,whole)) WITHOUT ROWID")?;
    crate::volume::discard_unpublished(db)?;
    let mut chunks = ChunkCache::default();
    let parents = store::RegionParents::with_region_budget(resources.cache_bytes);
    let mut loose = LooseParents::new(&source_root, &hash_method);
    for (index, version) in backups.into_iter().enumerate() {
        let PrimeVersion {
            id: source_id,
            created,
            base: base_id,
            delta: delta_id,
            file_count: expected_count,
            logical_bytes: expected_size,
        } = version;
        let started = Instant::now();
        let ordinal = i64::try_from(index + 1)?;
        if ordinal <= already_published {
            emit(&ImportEvent {
                index: index + 1,
                total,
                source_id,
                source_created: created,
                snapshot_id: Some(ordinal),
                status: "resumed",
                reachable_content_reverified: false,
                file_count: None,
                directory_count_including_root: None,
                logical_bytes: None,
                source_storage_bytes_read: None,
                raw_bytes_decoded: None,
                blob_cache_hits: None,
                chunk_cache_hits: None,
                unique_blobs_decoded: None,
                unique_chunks_decoded: None,
                encoding_profile: None,
                processing_seconds: started.elapsed().as_secs_f64(),
            })?;
            continue;
        }

        let note: String = if has_comments {
            source_db
                .prepare_cached("SELECT coalesce(comment,'') FROM backup WHERE id=?")?
                .query_row([source_id], |r| r.get(0))?
        } else {
            String::new()
        };
        let metadata = store::SnapshotMetadata::new(store::SnapshotKind::Imported, note)
            .with_context(|| format!("Prime Backup #{source_id} comment"))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = crate::metrics::import_counters();
        let fileset = crate::metrics::time(&crate::metrics::PB_FILESET_US);
        let files = effective_files(&source_db, base_id, delta_id)
            .with_context(|| format!("Prime Backup #{source_id} fileset metadata"))?;
        drop(fileset);
        crate::metrics::RECIPE_LANES_PEAK.store(0, Ordering::Relaxed);
        let fitted = resources.encoding_options(cfg.fit(expected_size));
        let mut stats = ReadStats::default();
        let (root, file_count, directory_count, logical_bytes) = build_tree(
            &tx,
            &mut ImportWriter {
                db: &tx,
                prime: PrimeSource {
                    db: &source_db,
                    root: &source_root,
                    hash_method: &hash_method,
                },
                chunks: &mut chunks,
            },
            &parents,
            &mut loose,
            files,
            fitted,
            &mut stats,
        )
        .with_context(|| format!("Prime Backup #{source_id} direct import"))?;
        let parent_bytes = loose.stored_bytes.swap(0, Ordering::Relaxed);
        stats.source_storage_bytes_read += parent_bytes;
        stats.raw_bytes_decoded += loose.raw_bytes.swap(0, Ordering::Relaxed);
        ensure!(
            file_count + directory_count.saturating_sub(1) == expected_count,
            "Prime Backup #{source_id} file count mismatch"
        );
        ensure!(
            logical_bytes == expected_size,
            "Prime Backup #{source_id} logical size mismatch"
        );
        let publish = crate::metrics::time(&crate::metrics::COMMIT_US);
        let snapshot_id = store::publish_at_with_metadata(&tx, root, created, &metadata)?;
        ensure!(
            snapshot_id == ordinal,
            "unexpected native snapshot ID during import"
        );
        progress.stage(
            ordinal,
            store::metadata_seal(snapshot_id, created, &root, &metadata),
        )?;
        crate::volume::commit(tx)?;
        drop(publish);
        emit(&ImportEvent {
            index: index + 1,
            total,
            source_id,
            source_created: created,
            snapshot_id: Some(snapshot_id),
            status: "imported",
            reachable_content_reverified: false,
            file_count: Some(file_count),
            directory_count_including_root: Some(directory_count),
            logical_bytes: Some(logical_bytes),
            source_storage_bytes_read: Some(stats.source_storage_bytes_read),
            raw_bytes_decoded: Some(stats.raw_bytes_decoded),
            blob_cache_hits: Some(stats.blob_cache_hits),
            chunk_cache_hits: Some(stats.chunk_cache_hits),
            unique_blobs_decoded: Some(stats.unique_blobs_decoded),
            unique_chunks_decoded: Some(stats.unique_chunks_decoded),
            encoding_profile: before.zip(crate::metrics::import_counters()).map(
                |(before, after)| {
                    let mut values: BTreeMap<_, _> = before
                        .into_iter()
                        .zip(after)
                        .map(|((name, start), (_, end))| (name, end - start))
                        .collect();
                    values.insert("parent_source_bytes", parent_bytes);
                    values.insert("mca_cache_peak_bytes", parents.resident_peak() as u64);
                    values.insert("region_batch_peak", stats.region_batch_peak as u64);
                    values.insert(
                        "recipe_lanes_peak",
                        crate::metrics::RECIPE_LANES_PEAK.load(Ordering::Relaxed),
                    );
                    values.insert("available_cores", resources.cores as u64);
                    values.insert("block_workers", fitted.workers as u64);
                    values.insert("zstd_level", fitted.zstd_level as u64);
                    values.insert("zstd_region_level", fitted.zstd_region_level as u64);
                    values.insert("lzma2_preset", u64::from(fitted.lzma2_preset));
                    values.insert("lzma2_region_preset", u64::from(fitted.lzma2_region_preset));
                    values.insert("pack_file_opens", stats.pack_file_opens);
                    values.insert("region_workers", fitted.region_workers as u64);
                    values
                },
            ),
            processing_seconds: started.elapsed().as_secs_f64(),
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
