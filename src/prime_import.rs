mod checkpoint;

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
    io::{Cursor, Read, Seek, SeekFrom},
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

fn read_fileset(db: &Connection, id: i64) -> Result<Vec<FileEntry>> {
    let mut statement = db.prepare(
        "SELECT f.path,f.role,f.mode,f.content,f.blob_id,
                f.blob_storage_method,f.blob_hash,f.blob_compress,f.blob_raw_size,f.blob_stored_size,
                b.id,b.storage_method,b.hash,b.compress,b.raw_size,b.stored_size
         FROM file AS f LEFT JOIN blob AS b ON b.id=f.blob_id
         WHERE f.fileset_id=? ORDER BY f.path",
    )?;
    let rows = statement.query_map([id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<Vec<u8>>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<Vec<u8>>>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, Option<i64>>(9)?,
            row.get::<_, Option<i64>>(10)?,
            row.get::<_, Option<i64>>(11)?,
            row.get::<_, Option<Vec<u8>>>(12)?,
            row.get::<_, Option<String>>(13)?,
            row.get::<_, Option<i64>>(14)?,
            row.get::<_, Option<i64>>(15)?,
        ))
    })?;
    let mut files = Vec::new();
    for row in rows {
        let (
            path,
            role,
            mode,
            content,
            blob_id,
            file_storage,
            file_hash,
            file_compression,
            file_raw_size,
            file_stored_size,
            db_blob_id,
            db_storage,
            db_hash,
            db_compression,
            db_raw_size,
            db_stored_size,
        ) = row?;
        let parts = path_parts(&path)?;
        for part in parts {
            tree::valid_name(part)?;
        }
        if role == 4 {
            ensure!(
                mode == 0 && content.is_none() && blob_id.is_none(),
                "invalid Prime removal record at {path:?}"
            );
            files.push(FileEntry {
                path,
                role,
                kind: 0,
                blob: None,
            });
            continue;
        }
        let kind = mode & FILE_TYPE_MASK;
        ensure!(
            kind == DIRECTORY || kind == REGULAR,
            "unsupported Prime Backup file type {mode:o} at {path:?}; only regular files and directories are supported"
        );
        let blob = if kind == DIRECTORY {
            ensure!(
                blob_id.is_none()
                    && file_storage.is_none()
                    && file_hash.is_none()
                    && file_compression.is_none()
                    && file_raw_size.is_none()
                    && file_stored_size.is_none()
                    && db_blob_id.is_none()
                    && content.is_none(),
                "directory record has blob data at {path:?}"
            );
            None
        } else {
            ensure!(
                content.is_none(),
                "inline file content is unsupported at {path:?}"
            );
            let blob_id = blob_id.context("regular file has no blob ID")?;
            ensure!(
                db_blob_id == Some(blob_id),
                "missing Prime blob row for {path:?}"
            );
            let storage = db_storage.context("Prime blob storage method missing")?;
            let hash = db_hash.context("Prime blob hash missing")?;
            let compression = db_compression.context("Prime blob compression missing")?;
            let raw_size = checked_size(
                db_raw_size.context("Prime blob raw size missing")?,
                "blob size",
            )?;
            let stored_size = checked_size(
                db_stored_size.context("Prime blob stored size missing")?,
                "stored blob size",
            )?;
            ensure!(
                file_storage == Some(storage)
                    && file_hash.as_ref() == Some(&hash)
                    && file_compression.as_deref() == Some(compression.as_str())
                    && file_raw_size == db_raw_size
                    && file_stored_size == db_stored_size,
                "file/blob metadata mismatch at {path:?}"
            );
            Some(Blob {
                storage,
                hash,
                compression,
                raw_size,
                stored_size,
            })
        };
        files.push(FileEntry {
            path,
            role,
            kind,
            blob,
        });
    }
    Ok(files)
}

fn path_parts(path: &str) -> Result<Vec<&str>> {
    ensure!(
        !path.is_empty() && !path.starts_with('/') && !path.contains('\\'),
        "unsupported absolute or non-portable Prime path: {path:?}"
    );
    let parts: Vec<_> = path.split('/').collect();
    ensure!(
        parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != ".."),
        "invalid Prime path: {path:?}"
    );
    Ok(parts)
}

fn effective_files(
    db: &Connection,
    base_id: i64,
    delta_id: i64,
) -> Result<BTreeMap<String, FileEntry>> {
    let base_relation: Option<i64> = db
        .query_row("SELECT base_id FROM fileset WHERE id=?", [base_id], |row| {
            row.get(0)
        })
        .optional()?;
    ensure!(
        base_relation == Some(0),
        "backup base fileset {base_id} is invalid"
    );
    let delta_relation: Option<i64> = db
        .query_row(
            "SELECT base_id FROM fileset WHERE id=?",
            [delta_id],
            |row| row.get(0),
        )
        .optional()?;
    ensure!(
        delta_relation == Some(base_id),
        "delta fileset {delta_id} does not refer to base fileset {base_id}"
    );
    let mut files = BTreeMap::new();
    for file in read_fileset(db, base_id)? {
        ensure!(
            file.role == 1,
            "invalid role in Prime base fileset at {:?}",
            file.path
        );
        ensure!(
            files.insert(file.path.clone(), file).is_none(),
            "duplicate Prime path"
        );
    }
    for delta in read_fileset(db, delta_id)? {
        match delta.role {
            2 | 3 => {
                files.insert(delta.path.clone(), delta);
            }
            4 => {
                files.remove(&delta.path);
            }
            role => bail!("invalid Prime delta role {role} at {:?}", delta.path),
        }
    }
    Ok(files)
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

fn chunks_for_blob(db: &Connection, blob_id: i64) -> Result<Vec<Chunk>> {
    let mut statement = db.prepare(
        "SELECT bg.chunk_group_offset+gc.chunk_offset,c.hash,c.compress,c.raw_size,
                c.stored_size,c.pack_id,c.pack_offset
         FROM blob_chunk_group_binding AS bg
         JOIN chunk_group_chunk_binding AS gc ON gc.chunk_group_id=bg.chunk_group_id
         JOIN chunk AS c ON c.id=gc.chunk_id
         WHERE bg.blob_id=? ORDER BY bg.chunk_group_offset+gc.chunk_offset",
    )?;
    let rows = statement.query_map([blob_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    let mut chunks = Vec::new();
    for row in rows {
        let (offset, hash, compression, raw_size, stored_size, pack_id, pack_offset) = row?;
        chunks.push(Chunk {
            offset: checked_size(offset, "chunk offset")?,
            hash,
            compression,
            raw_size: checked_size(raw_size, "chunk size")?,
            stored_size: checked_size(stored_size, "stored chunk size")?,
            pack_id,
            pack_offset: checked_size(pack_offset, "pack offset")?,
        });
    }
    Ok(chunks)
}

// Cache verified source bytes only. Pack boundaries never enter a Vault file manifest.
#[derive(Default)]
struct ChunkCache {
    // 源库离线且分卷只读；缓存句柄，不映射分卷内容。队尾是最近使用的卷。
    packs: VecDeque<(i64, File, u64)>,
    data: HashMap<Vec<u8>, std::sync::Arc<[u8]>>,
    order: VecDeque<Vec<u8>>,
    used: usize,
}
impl ChunkCache {
    const PACK_LIMIT: usize = 8;

    fn pack(&mut self, root: &Path, id: i64, stats: &mut ReadStats) -> Result<(&mut File, u64)> {
        if self.packs.back().is_none_or(|p| p.0 != id) {
            let entry = if let Some(i) = self.packs.iter().position(|p| p.0 == id) {
                self.packs.remove(i).unwrap()
            } else {
                if self.packs.len() == Self::PACK_LIMIT {
                    self.packs.pop_front();
                }
                let path = pack_path(root, id);
                let file = File::open(&path)
                    .with_context(|| format!("Prime pack missing: {}", path.display()))?;
                let size = file.metadata()?.len();
                stats.pack_file_opens += 1;
                (id, file, size)
            };
            self.packs.push_back(entry);
        }
        let (_, file, size) = self.packs.back_mut().unwrap();
        Ok((file, *size))
    }

    fn insert(&mut self, hash: Vec<u8>, bytes: std::sync::Arc<[u8]>) {
        while self.used + bytes.len() > 32 << 20 || self.order.len() >= 4096 {
            let oldest = self.order.pop_front().unwrap();
            self.used -= self.data.remove(&oldest).unwrap().len();
        }
        self.used += bytes.len();
        self.order.push_back(hash.clone());
        self.data.insert(hash, bytes);
    }
}

enum Segment {
    Cached(Cursor<std::sync::Arc<[u8]>>),
    Large(Box<VerifyingReader<Box<dyn Read>>>),
}
struct PackStream<'a> {
    prime: PrimeSource<'a>,
    chunks: std::vec::IntoIter<Chunk>,
    active: Option<Segment>,
    cache: &'a mut ChunkCache,
    stats: &'a mut ReadStats,
}
impl<'a> PackStream<'a> {
    fn new(
        prime: PrimeSource<'a>,
        blob: &Blob,
        cache: &'a mut ChunkCache,
        stats: &'a mut ReadStats,
    ) -> Result<Self> {
        let id = prime
            .db
            .query_row("SELECT id FROM blob WHERE hash=?", [&blob.hash], |r| {
                r.get(0)
            })?;
        let chunks = chunks_for_blob(prime.db, id)?;
        let mut offset = 0u64;
        for c in &chunks {
            ensure!(
                c.offset == offset
                    && c.pack_id > 0
                    && c.hash.len() == PrimeHasher::output_size(prime.hash_method)?,
                "invalid Prime chunk binding"
            );
            offset = offset
                .checked_add(c.raw_size)
                .context("Prime blob size overflow")?;
        }
        ensure!(offset == blob.raw_size, "Prime blob raw size mismatch");
        Ok(Self {
            prime,
            chunks: chunks.into_iter(),
            active: None,
            cache,
            stats,
        })
    }
    fn segment(&mut self, c: Chunk) -> Result<Segment> {
        if let Some(bytes) = self.cache.data.get(&c.hash) {
            ensure!(
                bytes.len() as u64 == c.raw_size,
                "cached Prime chunk size mismatch"
            );
            self.stats.chunk_cache_hits += 1;
            return Ok(Segment::Cached(Cursor::new(bytes.clone())));
        }
        let (pack, size) = self.cache.pack(self.prime.root, c.pack_id, self.stats)?;
        let end = c
            .pack_offset
            .checked_add(c.stored_size)
            .context("Prime pack offset overflow")?;
        ensure!(end <= size, "Prime chunk outside pack");
        pack.seek(SeekFrom::Start(c.pack_offset))?;
        self.stats.source_storage_bytes_read += c.stored_size;
        self.stats.raw_bytes_decoded += c.raw_size;
        self.stats.unique_chunks_decoded += 1;
        if c.raw_size > 1 << 20 {
            // The stream finishes before the next seek on the shared file position.
            let input = decompressor(&c.compression, pack.try_clone()?.take(c.stored_size))?;
            return Ok(Segment::Large(Box::new(VerifyingReader::new(
                input,
                self.prime.hash_method,
                c.hash,
                c.raw_size,
            )?)));
        }
        let input = decompressor(&c.compression, pack.take(c.stored_size))?;
        let mut reader =
            VerifyingReader::new(input, self.prime.hash_method, c.hash.clone(), c.raw_size)?;
        let mut bytes = vec![0; c.raw_size as usize];
        reader.read_exact(&mut bytes)?;
        reader.finish()?;
        let bytes: std::sync::Arc<[u8]> = bytes.into();
        self.cache.insert(c.hash, bytes.clone());
        Ok(Segment::Cached(Cursor::new(bytes)))
    }
    fn next_bytes(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(active) = &mut self.active {
                let n = match active {
                    Segment::Cached(r) => r.read(buf)?,
                    Segment::Large(r) => r.read(buf)?,
                };
                if n != 0 {
                    return Ok(n);
                }
                if let Some(Segment::Large(r)) = self.active.take() {
                    r.finish()?;
                }
            }
            let Some(chunk) = self.chunks.next() else {
                return Ok(0);
            };
            self.active = Some(self.segment(chunk)?);
        }
    }
}
impl Read for PackStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.next_bytes(buf)
            .map_err(|e| std::io::Error::other(format!("{e:#}")))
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
            .get(&path)
            .context("Prime directory node missing")?
        {
            builder.push(db, Some(name), *key)?;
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
mod tests {
    use super::*;
    use crate::{restore, store};
    use std::fs;
    use std::io::Write;

    struct Fixture {
        root: tempfile::TempDir,
        repo: PathBuf,
        fingerprint: Key,
        pack_two: PathBuf,
    }

    fn blob_hash(raw: &[u8]) -> Vec<u8> {
        blake3::hash(raw).as_bytes().to_vec()
    }

    #[test]
    fn hash_methods_match_known_vectors_and_reject_bad_lengths() -> Result<()> {
        assert_eq!(
            hex(&PrimeHasher::new("xxh128")?.finish()),
            "99aa06d3014798d86001c324468d497f"
        );
        assert_eq!(PrimeHasher::output_size("md5")?, 16);
        assert_eq!(PrimeHasher::output_size("blake3")?, 32);
        assert!(PrimeHasher::output_size("unknown").is_err());
        Ok(())
    }

    fn add_direct(root: &Path, raw: &[u8]) -> Result<()> {
        let hash = blob_hash(raw);
        let path = blob_path(root, &hash);
        fs::create_dir_all(path.parent().context("blob parent")?)?;
        fs::write(path, raw)?;
        Ok(())
    }

    #[test]
    fn loose_parent_requires_matching_source_bytes_and_verified_chain() -> Result<()> {
        use crate::{codec::Frame, store::ParentSource};
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("vault");
        store::init(&repo)?;
        let db = store::open(&repo)?;
        let raw = vec![0; 8192];
        let key = store::digest(tree::DATA, &raw);
        let blob = Blob {
            storage: 1,
            hash: blob_hash(&raw),
            compression: "plain".into(),
            raw_size: raw.len() as u64,
            stored_size: raw.len() as u64,
        };
        add_direct(tmp.path(), &raw)?;
        store::insert(
            &db,
            key,
            tree::DATA,
            raw.len(),
            Frame {
                tag: 13,
                inner: raw.len(),
                bytes: raw.clone(),
            },
        )?;
        let mut source = LooseParents::new(tmp.path(), "blake3");
        source.register(key, &blob);
        let cache = store::RegionParents::default();
        let load = |source: &LooseParents<'_>| {
            cache.decode(
                store::DecodeJob::read_for_extension(&db, key)?.unwrap(),
                Some(source),
            )
        };
        assert!(source.receipt(&key).unwrap().get().is_none());
        assert_eq!(load(&source)?.as_slice(), raw);
        assert_eq!(source.stored_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(load(&source)?.as_slice(), raw);
        assert_eq!(
            source.stored_bytes.load(Ordering::Relaxed),
            blob.stored_size
        );
        let changed = vec![42; raw.len()];
        fs::write(blob_path(tmp.path(), &blob.hash), &changed)?;
        assert!(
            load(&source)
                .unwrap_err()
                .to_string()
                .contains("Prime blob content hash mismatch")
        );
        // An internally consistent PB blob must also match the expected Vault key.
        add_direct(tmp.path(), &changed)?;
        source.entries.get_mut(&key).unwrap().0.hash = blob_hash(&changed);
        assert!(
            load(&source)
                .unwrap_err()
                .to_string()
                .contains("Prime region parent content mismatch")
        );
        db.execute("UPDATE frames SET seal=zeroblob(32)", [])?;
        assert!(store::DecodeJob::read_for_extension(&db, key).is_err());
        Ok(())
    }

    fn add_chunk_pack(root: &Path, id: i64, chunks: &[&[u8]]) -> Result<Vec<(i64, u64)>> {
        let path = pack_path(root, id);
        fs::create_dir_all(path.parent().context("pack parent")?)?;
        let mut pack = File::create(path)?;
        let mut entries = Vec::new();
        let mut offset = 0u64;
        for bytes in chunks {
            pack.write_all(bytes)?;
            entries.push((i64::try_from(bytes.len())?, offset));
            offset += bytes.len() as u64;
        }
        Ok(entries)
    }

    #[test]
    fn interleaved_packs_refresh_lru_and_validate_reopened_segments() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut cache = ChunkCache::default();
        let mut stats = ReadStats::default();
        let limit = ChunkCache::PACK_LIMIT as i64;
        for id in 1..=limit + 1 {
            add_chunk_pack(tmp.path(), id, &[&[id as u8]])?;
        }
        for id in (1..=limit).chain([1, limit + 1, 1]) {
            let (f, size) = cache.pack(tmp.path(), id, &mut stats)?;
            assert_eq!(size, 1);
            f.rewind()?;
            let mut b = [0];
            f.read_exact(&mut b)?;
            assert_eq!(b, [id as u8]);
        }
        assert_eq!(stats.pack_file_opens, (limit + 1) as u64);
        assert_eq!(cache.packs.len(), ChunkCache::PACK_LIMIT);
        assert!(!cache.packs.iter().any(|p| p.0 == 2));
        let chunk = Chunk {
            offset: 0,
            hash: blob_hash(&[2]),
            compression: "plain".into(),
            raw_size: 1,
            stored_size: 1,
            pack_id: 2,
            pack_offset: 0,
        };
        fs::write(pack_path(tmp.path(), 2), [99])?;
        let mut stream = PackStream {
            prime: PrimeSource {
                db: &db,
                root: tmp.path(),
                hash_method: "blake3",
            },
            chunks: Vec::new().into_iter(),
            active: None,
            cache: &mut cache,
            stats: &mut stats,
        };
        assert!(
            stream
                .segment(chunk.clone())
                .err()
                .unwrap()
                .to_string()
                .contains("content hash mismatch")
        );
        assert!(
            stream
                .segment(Chunk {
                    pack_offset: 1,
                    ..chunk
                })
                .err()
                .unwrap()
                .to_string()
                .contains("outside pack")
        );
        assert_eq!(stats.pack_file_opens, (limit + 2) as u64);
        Ok(())
    }

    fn fixture() -> Result<Fixture> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("prime");
        fs::create_dir_all(&source)?;
        fs::create_dir_all(source.join("blobs"))?;
        fs::create_dir_all(source.join("packs"))?;

        let alpha = b"alpha";
        let bravo = b"bravo";
        let chunk_one = b"chunk-one";
        let chunk_two = b"chunk-two";
        let chunk_three = b"chunk-three";
        add_direct(&source, alpha)?;
        add_direct(&source, bravo)?;
        let pack_one_entries = add_chunk_pack(&source, 1, &[chunk_one, chunk_two])?;
        let pack_two_entries = add_chunk_pack(&source, 2, &[chunk_three])?;
        let pack_two = pack_path(&source, 2);

        let alpha_hash = blob_hash(alpha);
        let bravo_hash = blob_hash(bravo);
        let first_blob = [chunk_one.as_slice(), chunk_two.as_slice()].concat();
        let second_blob = [chunk_one.as_slice(), chunk_three.as_slice()].concat();
        let first_blob_hash = blob_hash(&first_blob);
        let second_blob_hash = blob_hash(&second_blob);
        let c1_hash = blob_hash(chunk_one);
        let c2_hash = blob_hash(chunk_two);
        let c3_hash = blob_hash(chunk_three);
        let db_path = source.join(DB_NAME);
        let db = Connection::open(&db_path)?;
        db.execute_batch(
            "CREATE TABLE db_meta(magic INTEGER PRIMARY KEY,version INTEGER,hash_method TEXT);
             INSERT INTO db_meta VALUES(0,4,'blake3');
             CREATE TABLE backup(id INTEGER PRIMARY KEY,timestamp INTEGER,timestamp_ns_part INTEGER,
                 fileset_id_base INTEGER,fileset_id_delta INTEGER,file_count INTEGER,file_raw_size_sum INTEGER);
             CREATE TABLE fileset(id INTEGER PRIMARY KEY,base_id INTEGER);
             CREATE TABLE file(fileset_id INTEGER,path TEXT,role INTEGER,mode INTEGER,content BLOB,
                 blob_id INTEGER,blob_storage_method INTEGER,blob_hash BLOB,blob_compress TEXT,
                 blob_raw_size INTEGER,blob_stored_size INTEGER,PRIMARY KEY(fileset_id,path));
             CREATE TABLE blob(id INTEGER PRIMARY KEY,storage_method INTEGER,hash BLOB,compress TEXT,
                 raw_size INTEGER,stored_size INTEGER);
             CREATE TABLE chunk(id INTEGER PRIMARY KEY,hash BLOB,compress TEXT,raw_size INTEGER,
                 stored_size INTEGER,pack_id INTEGER,pack_offset INTEGER);
             CREATE TABLE chunk_group_chunk_binding(chunk_group_id INTEGER,chunk_offset INTEGER,chunk_id INTEGER);
             CREATE TABLE blob_chunk_group_binding(blob_id INTEGER,chunk_group_offset INTEGER,chunk_group_id INTEGER);",
        )?;

        let a_raw_size = alpha.len() as i64;
        let b_raw_size = first_blob.len() as i64;
        let next_b_size = second_blob.len() as i64;
        db.execute("INSERT INTO fileset VALUES(1,0)", [])?;
        db.execute("INSERT INTO fileset VALUES(2,1)", [])?;
        db.execute("INSERT INTO fileset VALUES(3,1)", [])?;
        db.execute(
            "INSERT INTO backup VALUES(1,100,0,1,2,3,?)",
            [a_raw_size + b_raw_size],
        )?;
        db.execute(
            "INSERT INTO backup VALUES(2,101,0,1,3,3,?)",
            [bravo.len() as i64 + next_b_size],
        )?;

        db.execute(
            "INSERT INTO blob VALUES(1,1,?,'plain',?,?)",
            params![alpha_hash, alpha.len() as i64, alpha.len() as i64],
        )?;
        db.execute(
            "INSERT INTO blob VALUES(2,2,?,'plain',?,?)",
            params![
                first_blob_hash,
                first_blob.len() as i64,
                first_blob.len() as i64
            ],
        )?;
        db.execute(
            "INSERT INTO blob VALUES(3,1,?,'plain',?,?)",
            params![bravo_hash, bravo.len() as i64, bravo.len() as i64],
        )?;
        db.execute(
            "INSERT INTO blob VALUES(4,2,?,'plain',?,?)",
            params![
                second_blob_hash,
                second_blob.len() as i64,
                second_blob.len() as i64
            ],
        )?;

        let row = |fileset_id: i64,
                   path: &str,
                   role: i64,
                   mode: i64,
                   blob_id: Option<i64>,
                   storage: Option<i64>,
                   hash: Option<&[u8]>,
                   compression: Option<&str>,
                   raw_size: Option<i64>,
                   stored_size: Option<i64>| {
            db.execute(
                "INSERT INTO file VALUES(?,?,?,?,NULL,?,?,?,?,?,?)",
                params![
                    fileset_id,
                    path,
                    role,
                    mode,
                    blob_id,
                    storage,
                    hash,
                    compression,
                    raw_size,
                    stored_size
                ],
            )
        };
        row(1, "world", 1, 0o40777, None, None, None, None, None, None)?;
        row(
            1,
            "world/a.txt",
            1,
            0o100666,
            Some(1),
            Some(1),
            Some(&alpha_hash),
            Some("plain"),
            Some(alpha.len() as i64),
            Some(alpha.len() as i64),
        )?;
        row(
            1,
            "world/b.bin",
            1,
            0o100666,
            Some(2),
            Some(2),
            Some(&first_blob_hash),
            Some("plain"),
            Some(first_blob.len() as i64),
            Some(first_blob.len() as i64),
        )?;
        row(
            3,
            "world/a.txt",
            2,
            0o100666,
            Some(3),
            Some(1),
            Some(&bravo_hash),
            Some("plain"),
            Some(bravo.len() as i64),
            Some(bravo.len() as i64),
        )?;
        row(
            3,
            "world/b.bin",
            2,
            0o100666,
            Some(4),
            Some(2),
            Some(&second_blob_hash),
            Some("plain"),
            Some(second_blob.len() as i64),
            Some(second_blob.len() as i64),
        )?;

        for (id, hash, raw, stored, pack, offset) in [
            (
                1,
                c1_hash,
                chunk_one.len() as i64,
                pack_one_entries[0].0,
                1,
                pack_one_entries[0].1,
            ),
            (
                2,
                c2_hash,
                chunk_two.len() as i64,
                pack_one_entries[1].0,
                1,
                pack_one_entries[1].1,
            ),
            (
                3,
                c3_hash,
                chunk_three.len() as i64,
                pack_two_entries[0].0,
                2,
                pack_two_entries[0].1,
            ),
        ] {
            db.execute(
                "INSERT INTO chunk VALUES(?,?,'plain',?,?,?,?)",
                params![id, hash, raw, stored, pack, offset as i64],
            )?;
        }
        db.execute("INSERT INTO chunk_group_chunk_binding VALUES(10,0,1)", [])?;
        db.execute(
            "INSERT INTO chunk_group_chunk_binding VALUES(10,?,2)",
            [chunk_one.len() as i64],
        )?;
        db.execute("INSERT INTO chunk_group_chunk_binding VALUES(11,0,1)", [])?;
        db.execute(
            "INSERT INTO chunk_group_chunk_binding VALUES(11,?,3)",
            [chunk_one.len() as i64],
        )?;
        db.execute("INSERT INTO blob_chunk_group_binding VALUES(2,0,10)", [])?;
        db.execute("INSERT INTO blob_chunk_group_binding VALUES(4,0,11)", [])?;
        db.execute_batch("ALTER TABLE backup ADD COLUMN comment TEXT; UPDATE backup SET comment='init world' WHERE id=1")?;
        db.close().map_err(|(_, err)| err)?;

        let repo = root.path().join("vault");
        store::init(&repo)?;
        let fingerprint = database_fingerprint(&db_path)?;
        Ok(Fixture {
            root,
            repo,
            fingerprint,
            pack_two,
        })
    }

    #[test]
    fn imports_history_from_database_and_reuses_shared_chunks() -> Result<()> {
        let fixture = fixture()?;
        let source = fixture.root.path().join("prime");
        let mut db = store::open(&fixture.repo)?;
        let mut events = Vec::new();
        run(
            &mut db,
            &fixture.repo,
            &source,
            fixture.fingerprint,
            Options {
                strict: true,
                ..Options::default()
            },
            crate::resources::WorkerBudget::new(None, None)?,
            |event| {
                events.push((
                    event.source_id,
                    event.status,
                    event.logical_bytes,
                    event.chunk_cache_hits,
                    event.unique_chunks_decoded,
                ));
                Ok(())
            },
        )?;
        let first = store::snapshot_info(&db, 1)?;
        assert_eq!(first.metadata.note, "init world");
        assert_eq!(first.metadata.kind, store::SnapshotKind::Imported);
        assert_eq!(first.created, 100);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], (1, "imported", Some(23), Some(0), Some(2)));
        assert_eq!(events[1], (2, "imported", Some(25), Some(1), Some(1)));

        let first = fixture.root.path().join("restored-first");
        let second = fixture.root.path().join("restored-second");
        restore::run(&mut db, &fixture.repo, 1, &first)?;
        restore::run(&mut db, &fixture.repo, 2, &second)?;
        assert_eq!(fs::read(first.join("world/a.txt"))?, b"alpha");
        assert_eq!(fs::read(first.join("world/b.bin"))?, b"chunk-onechunk-two");
        assert_eq!(fs::read(second.join("world/a.txt"))?, b"bravo");
        assert_eq!(
            fs::read(second.join("world/b.bin"))?,
            b"chunk-onechunk-three"
        );

        let mut resumed = Vec::new();
        run(
            &mut db,
            &fixture.repo,
            &source,
            fixture.fingerprint,
            Options::default(),
            crate::resources::WorkerBudget::new(None, None)?,
            |event| {
                resumed.push(event.status);
                Ok(())
            },
        )?;
        assert_eq!(resumed, ["resumed", "resumed"]);
        assert!(fixture.pack_two.is_file());
        Ok(())
    }

    fn import_events(repo: &Path, source: &Path) -> Result<Vec<&'static str>> {
        let mut db = store::open(repo)?;
        let mut events = Vec::new();
        run(
            &mut db,
            repo,
            source,
            database_fingerprint(&source.join(DB_NAME))?,
            Options::default(),
            crate::resources::WorkerBudget::new(None, None)?,
            |e| {
                events.push(e.status);
                Ok(())
            },
        )?;
        Ok(events)
    }

    #[test]
    fn identical_versions_at_the_same_time_are_distinct_native_snapshots() -> Result<()> {
        let f = fixture()?;
        let src = f.root.path().join("prime");
        Connection::open(src.join(DB_NAME))?.execute("INSERT INTO backup SELECT 42,timestamp,timestamp_ns_part,fileset_id_base,fileset_id_delta,file_count,file_raw_size_sum,comment FROM backup WHERE id=2", [])?;
        assert_eq!(import_events(&f.repo, &src)?, ["imported"; 3]);
        let db = store::open(&f.repo)?;
        let a = store::snapshot_info(&db, 2)?;
        let b = store::snapshot_info(&db, 3)?;
        assert_eq!(
            (a.root, a.created, a.metadata.note),
            (b.root, b.created, b.metadata.note)
        );
        assert_eq!(import_events(&f.repo, &src)?, ["resumed"; 3]);
        Ok(())
    }

    #[test]
    fn import_crash_child() -> Result<()> {
        let Some(parent) = std::env::var_os("ANVIL_TEST_PB_CRASH_ROOT") else {
            return Ok(());
        };
        let parent = PathBuf::from(parent);
        import_events(&parent.join("vault"), &parent.join("prime"))?;
        bail!("fault injection did not fire")
    }

    #[test]
    fn checkpoint_resumes_only_the_generation_actually_published() -> Result<()> {
        for point in ["before-index", "after-index", "after-current"] {
            let f = fixture()?;
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "prime_import::tests::import_crash_child"])
                .env("ANVIL_TEST_PB_CRASH_ROOT", f.root.path())
                .env("ANVIL_TEST_VOLUME_EXIT", point)
                .output()?;
            assert_eq!(status.status.code(), Some(87), "{status:?}");
            crate::volume::rebuild(&f.repo)?;
            let expected = if point == "after-current" {
                "resumed"
            } else {
                "imported"
            };
            assert_eq!(
                import_events(&f.repo, &f.root.path().join("prime"))?,
                [expected, "imported"]
            );
            assert_eq!(crate::maintenance::verify(&mut store::open(&f.repo)?)?.0, 2);
        }
        Ok(())
    }

    #[test]
    fn checkpoint_rejects_mixed_deleted_or_unrecognized_history() -> Result<()> {
        let f = fixture()?;
        let source = f.root.path().join("prime");
        let state = f.repo.with_extension("prime-import-state");
        import_events(&f.repo, &source)?;
        let saved = fs::read(&state)?;
        fs::remove_file(&state)?;
        assert!(
            import_events(&f.repo, &source)
                .unwrap_err()
                .to_string()
                .contains("no import checkpoint")
        );
        fs::write(&state, b"corrupt")?;
        assert!(import_events(&f.repo, &source).is_err());
        fs::write(&state, &saved)?;
        let repo = f.repo.canonicalize()?;
        let mut db = store::open(&repo)?;
        assert!(checkpoint::Progress::open(&db, &repo, [42; 32], 2).is_err());
        let other = f.root.path().join("other");
        store::init(&other)?;
        fs::write(other.with_extension("prime-import-state"), saved)?;
        assert!(import_events(&other, &source).is_err());
        // 即使保留编号、类型和有效封签，内容不同的已发布历史也不是原导入前缀。
        let s = store::snapshot_info(&db, 1)?;
        let tx = db.transaction()?;
        let m = store::SnapshotMetadata::new(store::SnapshotKind::Imported, "changed")?;
        tx.execute(
            "UPDATE snapshots SET note=?,metadata_seal=? WHERE id=1",
            params![m.note, store::metadata_seal(s.id, s.created, &s.root, &m)],
        )?;
        assert!(checkpoint::Progress::open(&tx, &repo, f.fingerprint, 2).is_err());
        tx.rollback()?;
        crate::maintenance::delete(&mut db, 1, 1)?;
        assert!(checkpoint::Progress::open(&db, &repo, f.fingerprint, 2).is_err());
        crate::maintenance::delete(&mut db, 2, 2)?;
        fs::remove_file(&state)?;
        assert!(checkpoint::Progress::open(&db, &repo, f.fingerprint, 2).is_err());
        // 外部状态被丢弃不妨碍普通原生备份；同样不能把任务接到普通快照之后。
        assert_eq!(backup::run(&mut db, &repo, &source, Options::default())?, 3);
        assert!(import_events(&repo, &source).is_err());
        Ok(())
    }

    #[test]
    fn failed_backup_does_not_publish_partial_snapshot_or_cache() -> Result<()> {
        let fixture = fixture()?;
        fs::remove_file(&fixture.pack_two)?;
        let source = fixture.root.path().join("prime");
        let mut db = store::open(&fixture.repo)?;
        let result = run(
            &mut db,
            &fixture.repo,
            &source,
            fixture.fingerprint,
            Options::default(),
            crate::resources::WorkerBudget::new(None, None)?,
            |_| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM snapshots", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM temp.pb_files", [], |row| row
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }
}
