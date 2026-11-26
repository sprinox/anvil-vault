use crate::{
    backup,
    codec::{BLOCK, Frame, Options},
    hex_encode as hex,
    store::{self, Key},
    tree::{self, Builder, DATA, DIR, FILE},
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
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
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
    file_count: Option<u64>,
    directory_count_including_root: Option<u64>,
    logical_bytes: Option<u64>,
    source_storage_bytes_read: Option<u64>,
    raw_bytes_decoded: Option<u64>,
    blob_cache_hits: Option<u64>,
    chunk_cache_hits: Option<u64>,
    unique_blobs_decoded: Option<u64>,
    unique_chunks_decoded: Option<u64>,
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

struct VerifyingReader {
    inner: Box<dyn Read>,
    hasher: PrimeHasher,
    expected_hash: Vec<u8>,
    expected_size: u64,
    read_size: u64,
}

impl VerifyingReader {
    fn new(inner: Box<dyn Read>, method: &str, hash: Vec<u8>, size: u64) -> Result<Self> {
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

impl Read for VerifyingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.read_size = self.read_size.saturating_add(count as u64);
        self.hasher.update(&buf[..count]);
        Ok(count)
    }
}

fn decompressor<R: Read + 'static>(method: &str, reader: R) -> Result<Box<dyn Read>> {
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

fn cache_blob(db: &Connection, source: &str, blob: &Blob) -> Result<Option<Key>> {
    let cached: Option<(i64, Key)> = db
        .query_row(
            "SELECT raw_size,node FROM prime_import_blobs WHERE source=? AND hash=?",
            params![source, blob.hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((raw_size, key)) = cached else {
        return Ok(None);
    };
    ensure!(
        checked_size(raw_size, "cached blob size")? == blob.raw_size,
        "cached Prime blob size changed"
    );
    let kind: Option<u8> = db
        .query_row("SELECT kind FROM objects WHERE key=?", [key], |row| {
            row.get(0)
        })
        .optional()?;
    if kind.is_some_and(|kind| matches!(kind, DATA | FILE | 2)) {
        Ok(Some(key))
    } else {
        db.execute(
            "DELETE FROM prime_import_blobs WHERE source=? AND hash=?",
            params![source, blob.hash],
        )?;
        Ok(None)
    }
}

fn save_blob_cache(db: &Connection, source: &str, blob: &Blob, key: Key) -> Result<()> {
    db.execute(
        "INSERT INTO prime_import_blobs(source,hash,raw_size,node) VALUES(?,?,?,?)
         ON CONFLICT(source,hash) DO UPDATE SET raw_size=excluded.raw_size,node=excluded.node",
        params![source, blob.hash, blob.raw_size as i64, key],
    )?;
    Ok(())
}

/// Input database, storage directory and cache namespace for one import run.
#[derive(Clone, Copy)]
struct PrimeSource<'a> {
    db: &'a Connection,
    root: &'a Path,
    name: &'a str,
    hash_method: &'a str,
}

fn import_blob(
    db: &Connection,
    prime: PrimeSource<'_>,
    blob: &Blob,
    path: &str,
    cfg: Options,
    stats: &mut ReadStats,
) -> Result<Key> {
    ensure!(
        blob.hash.len() == PrimeHasher::output_size(prime.hash_method)?,
        "invalid Prime blob hash length at {path:?}"
    );
    if let Some(key) = cache_blob(db, prime.name, blob)? {
        stats.blob_cache_hits += 1;
        return Ok(key);
    }
    let key = match blob.storage {
        1 => {
            let path_on_disk = blob_path(prime.root, &blob.hash);
            let metadata = fs::metadata(&path_on_disk)
                .with_context(|| format!("Prime blob missing: {}", path_on_disk.display()))?;
            ensure!(
                metadata.len() == blob.stored_size,
                "Prime blob stored size mismatch at {}",
                path_on_disk.display()
            );
            let decoded = decompressor(&blob.compression, File::open(&path_on_disk)?)?;
            stats.source_storage_bytes_read = stats
                .source_storage_bytes_read
                .saturating_add(blob.stored_size);
            stats.raw_bytes_decoded = stats.raw_bytes_decoded.saturating_add(blob.raw_size);
            stats.unique_blobs_decoded += 1;
            let mut reader =
                VerifyingReader::new(decoded, prime.hash_method, blob.hash.clone(), blob.raw_size)?;
            let key = backup::blocks(db, &mut reader, Path::new(path), path, blob.raw_size, cfg)?;
            reader.finish()?;
            key
        }
        2 => import_chunked_blob(db, prime, blob, path, cfg, stats)?,
        method => bail!("unsupported Prime blob storage method {method} at {path:?}"),
    };
    save_blob_cache(db, prime.name, blob, key)?;
    Ok(key)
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

fn encode_cached_blocks(blocks: &[(Key, u32)]) -> Result<Vec<u8>> {
    let count: u32 = blocks
        .len()
        .try_into()
        .context("too many blocks in Prime chunk")?;
    let mut encoded = Vec::with_capacity(4 + blocks.len() * 36);
    encoded.extend_from_slice(&count.to_le_bytes());
    for (key, size) in blocks {
        encoded.extend_from_slice(&size.to_le_bytes());
        encoded.extend_from_slice(key);
    }
    Ok(encoded)
}

fn decode_cached_blocks(encoded: &[u8]) -> Result<Vec<(Key, u32)>> {
    ensure!(encoded.len() >= 4, "short Prime chunk cache entry");
    let count = u32::from_le_bytes(encoded[..4].try_into()?) as usize;
    ensure!(
        count > 0 && encoded.len() == 4usize.saturating_add(count.saturating_mul(36)),
        "invalid Prime chunk cache entry"
    );
    let mut blocks = Vec::with_capacity(count);
    let mut offset = 4;
    for _ in 0..count {
        let size = u32::from_le_bytes(encoded[offset..offset + 4].try_into()?);
        let key = encoded[offset + 4..offset + 36].try_into()?;
        ensure!(
            size > 0 && size as usize <= BLOCK,
            "invalid cached Prime data block size"
        );
        blocks.push((key, size));
        offset += 36;
    }
    Ok(blocks)
}

fn cached_chunk_blocks(
    db: &Connection,
    source: &str,
    chunk: &Chunk,
) -> Result<Option<Vec<(Key, u32)>>> {
    let cached: Option<(i64, Vec<u8>)> = db
        .query_row(
            "SELECT raw_size,blocks FROM prime_import_chunks WHERE source=? AND hash=?",
            params![source, chunk.hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((raw_size, encoded)) = cached else {
        return Ok(None);
    };
    if checked_size(raw_size, "cached chunk size")? != chunk.raw_size {
        db.execute(
            "DELETE FROM prime_import_chunks WHERE source=? AND hash=?",
            params![source, chunk.hash],
        )?;
        return Ok(None);
    }
    let blocks = decode_cached_blocks(&encoded)?;
    let total: u64 = blocks.iter().map(|(_, size)| u64::from(*size)).sum();
    if total != chunk.raw_size {
        db.execute(
            "DELETE FROM prime_import_chunks WHERE source=? AND hash=?",
            params![source, chunk.hash],
        )?;
        return Ok(None);
    }
    for (key, _) in &blocks {
        let kind: Option<u8> = db
            .query_row("SELECT kind FROM objects WHERE key=?", [key], |row| {
                row.get(0)
            })
            .optional()?;
        if kind != Some(DATA) {
            db.execute(
                "DELETE FROM prime_import_chunks WHERE source=? AND hash=?",
                params![source, chunk.hash],
            )?;
            return Ok(None);
        }
    }
    Ok(Some(blocks))
}

fn decode_prime_chunk(
    root: &Path,
    hash_method: &str,
    chunk: &Chunk,
    stats: &mut ReadStats,
) -> Result<Vec<u8>> {
    ensure!(chunk.pack_id > 0, "invalid Prime pack ID");
    let path = pack_path(root, chunk.pack_id);
    let mut pack =
        File::open(&path).with_context(|| format!("Prime pack missing: {}", path.display()))?;
    let pack_len = pack.metadata()?.len();
    let stop = chunk
        .pack_offset
        .checked_add(chunk.stored_size)
        .context("Prime pack entry offset overflow")?;
    ensure!(
        stop <= pack_len,
        "Prime pack entry is outside {}",
        path.display()
    );
    pack.seek(SeekFrom::Start(chunk.pack_offset))?;
    let stored_len: usize = chunk
        .stored_size
        .try_into()
        .context("Prime chunk too large")?;
    let mut stored = vec![0; stored_len];
    pack.read_exact(&mut stored)?;
    stats.source_storage_bytes_read = stats
        .source_storage_bytes_read
        .saturating_add(chunk.stored_size);

    let decoded = decompressor(&chunk.compression, Cursor::new(stored))?;
    let raw_len: usize = chunk.raw_size.try_into().context("Prime chunk too large")?;
    let mut raw = Vec::with_capacity(raw_len);
    decoded
        .take(chunk.raw_size.saturating_add(1))
        .read_to_end(&mut raw)?;
    ensure!(
        raw.len() == raw_len,
        "Prime chunk raw size mismatch at pack {} offset {}",
        chunk.pack_id,
        chunk.pack_offset
    );
    let mut hash = PrimeHasher::new(hash_method)?;
    hash.update(&raw);
    ensure!(
        hash.finish() == chunk.hash,
        "Prime chunk content hash mismatch"
    );
    stats.raw_bytes_decoded = stats.raw_bytes_decoded.saturating_add(chunk.raw_size);
    stats.unique_chunks_decoded += 1;
    Ok(raw)
}

fn store_chunk_blocks(
    db: &Connection,
    raw: &[u8],
    path: &str,
    cfg: Options,
) -> Result<Vec<(Key, u32)>> {
    let mut blocks = Vec::new();
    for part in raw.chunks(BLOCK) {
        let key = store::digest(DATA, part);
        if !store::exists(db, &key)? {
            let mca = Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mca"));
            store::insert(db, key, DATA, part.len(), Frame::encode(part, mca, cfg)?)?;
        }
        blocks.push((key, part.len().try_into()?));
    }
    Ok(blocks)
}

fn import_chunked_blob(
    db: &Connection,
    prime: PrimeSource<'_>,
    blob: &Blob,
    path: &str,
    cfg: Options,
    stats: &mut ReadStats,
) -> Result<Key> {
    let blob_id: i64 = prime
        .db
        .query_row("SELECT id FROM blob WHERE hash=?", [&blob.hash], |row| {
            row.get(0)
        })
        .optional()?
        .context("chunked Prime blob row disappeared")?;
    let chunks = chunks_for_blob(prime.db, blob_id)?;
    ensure!(
        !chunks.is_empty() || blob.raw_size == 0,
        "Prime chunked blob has no chunks"
    );
    let mut offset = 0u64;
    let mut blob_hash = PrimeHasher::new(prime.hash_method)?;
    let mut data_blocks = Vec::new();

    for chunk in &chunks {
        ensure!(
            chunk.offset == offset,
            "Prime blob chunk offsets are not contiguous"
        );
        let blocks = if let Some(blocks) = cached_chunk_blocks(db, prime.name, chunk)? {
            stats.chunk_cache_hits += 1;
            blocks
        } else {
            let raw = decode_prime_chunk(prime.root, prime.hash_method, chunk, stats)?;
            let blocks = store_chunk_blocks(db, &raw, path, cfg)?;
            let encoded = encode_cached_blocks(&blocks)?;
            db.execute(
                "INSERT INTO prime_import_chunks(source,hash,raw_size,blocks) VALUES(?,?,?,?)
                 ON CONFLICT(source,hash) DO UPDATE SET raw_size=excluded.raw_size,blocks=excluded.blocks",
                params![prime.name, chunk.hash, chunk.raw_size as i64, encoded],
            )?;
            blocks
        };
        let mut chunk_size = 0u64;
        let mut chunk_hash = PrimeHasher::new(prime.hash_method)?;
        for (key, part_size) in blocks {
            let (kind, raw) = store::load(db, &key)?;
            ensure!(
                kind == DATA && raw.len() == part_size as usize,
                "invalid cached Prime data block"
            );
            chunk_hash.update(&raw);
            blob_hash.update(&raw);
            chunk_size = chunk_size.saturating_add(u64::from(part_size));
            data_blocks.push((key, part_size));
        }
        ensure!(
            chunk_size == chunk.raw_size,
            "cached Prime chunk size mismatch"
        );
        ensure!(
            chunk_hash.finish() == chunk.hash,
            "cached Prime chunk content hash mismatch"
        );
        offset = offset
            .checked_add(chunk.raw_size)
            .context("Prime blob size overflow")?;
    }
    ensure!(offset == blob.raw_size, "Prime blob raw size mismatch");
    ensure!(
        blob_hash.finish() == blob.hash,
        "Prime blob content hash mismatch"
    );

    if data_blocks.is_empty() {
        let key = store::digest(DATA, &[]);
        if !store::exists(db, &key)? {
            store::insert(db, key, DATA, 0, Frame::encode(&[], false, cfg)?)?;
        }
        data_blocks.push((key, 0));
    }
    if data_blocks.len() == 1 && blob.raw_size <= BLOCK as u64 {
        return Ok(data_blocks[0].0);
    }
    let mut builder = Builder::new(FILE, cfg);
    for (key, _) in data_blocks {
        builder.push(db, None, key)?;
    }
    builder.finish(db)
}

fn build_tree(
    db: &Connection,
    prime: PrimeSource<'_>,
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

    for (path, file) in &files {
        let parts = path_parts(path)?;
        for n in 1..parts.len() {
            directories.insert(parts[..n].join("/"));
        }
        if file.kind == DIRECTORY {
            directories.insert(path.clone());
        } else {
            let blob = file.blob.as_ref().context("regular file blob missing")?;
            let node = import_blob(db, prime, blob, path, cfg, stats)
                .with_context(|| format!("Prime file {path:?}"))?;
            file_nodes.insert(path.clone(), node);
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
    let source = source_root.to_string_lossy().into_owned();
    let backups = backups(&source_db)?;
    store::ensure_prime_import_schema(db)?;
    let total = backups.len();
    let has_comments = source_db
        .prepare("SELECT 1 FROM pragma_table_info('backup') WHERE name='comment'")?
        .exists([])?;
    db.execute_batch("CREATE TEMP TABLE IF NOT EXISTS prior(pos INTEGER PRIMARY KEY,key BLOB)")?;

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
        if let Some(snapshot_id) =
            store::prime_import_status(db, &source, &fingerprint, source_id, created)?
        {
            emit(&ImportEvent {
                index: index + 1,
                total,
                source_id,
                source_created: created,
                snapshot_id: Some(snapshot_id),
                status: "resumed",
                file_count: None,
                directory_count_including_root: None,
                logical_bytes: None,
                source_storage_bytes_read: None,
                raw_bytes_decoded: None,
                blob_cache_hits: None,
                chunk_cache_hits: None,
                unique_blobs_decoded: None,
                unique_chunks_decoded: None,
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
        ensure!(
            store::prime_import_status(&tx, &source, &fingerprint, source_id, created)?.is_none(),
            "Prime import state changed while acquiring repository transaction"
        );
        let files = effective_files(&source_db, base_id, delta_id)
            .with_context(|| format!("Prime Backup #{source_id} fileset metadata"))?;
        let mut stats = ReadStats::default();
        let (root, file_count, directory_count, logical_bytes) = build_tree(
            &tx,
            PrimeSource {
                db: &source_db,
                root: &source_root,
                name: &source,
                hash_method: &hash_method,
            },
            files,
            cfg.fit(expected_size),
            &mut stats,
        )
        .with_context(|| format!("Prime Backup #{source_id} direct import"))?;
        ensure!(
            file_count + directory_count.saturating_sub(1) == expected_count,
            "Prime Backup #{source_id} file count mismatch"
        );
        ensure!(
            logical_bytes == expected_size,
            "Prime Backup #{source_id} logical size mismatch"
        );
        let snapshot_id = store::publish_at_with_metadata(&tx, root, created, &metadata)?;
        store::record_prime_import(&tx, &source, &fingerprint, source_id, created, snapshot_id)?;
        tx.commit()?;
        emit(&ImportEvent {
            index: index + 1,
            total,
            source_id,
            source_created: created,
            snapshot_id: Some(snapshot_id),
            status: "imported",
            file_count: Some(file_count),
            directory_count_including_root: Some(directory_count),
            logical_bytes: Some(logical_bytes),
            source_storage_bytes_read: Some(stats.source_storage_bytes_read),
            raw_bytes_decoded: Some(stats.raw_bytes_decoded),
            blob_cache_hits: Some(stats.blob_cache_hits),
            chunk_cache_hits: Some(stats.chunk_cache_hits),
            unique_blobs_decoded: Some(stats.unique_blobs_decoded),
            unique_chunks_decoded: Some(stats.unique_chunks_decoded),
            processing_seconds: started.elapsed().as_secs_f64(),
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{restore, store};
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
            |event| {
                resumed.push(event.status);
                Ok(())
            },
        )?;
        assert_eq!(resumed, ["resumed", "resumed"]);
        assert!(fixture.pack_two.is_file());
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
            |_| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM snapshots", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM prime_imports", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM prime_import_chunks", [], |row| row
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }
}
