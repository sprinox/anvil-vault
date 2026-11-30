//! 按 PB 分卷中的 chunk 顺序读出经过校验的字节流，不将切块边界带入 Vault。
use super::*;
use std::{
    collections::VecDeque,
    io::{Cursor, Seek, SeekFrom},
};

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
pub(super) struct ChunkCache {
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
pub(super) struct PackStream<'a> {
    prime: PrimeSource<'a>,
    chunks: std::vec::IntoIter<Chunk>,
    active: Option<Segment>,
    cache: &'a mut ChunkCache,
    stats: &'a mut ReadStats,
}
impl<'a> PackStream<'a> {
    pub(super) fn new(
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

#[cfg(test)]
mod tests {
    use super::super::tests::{add_chunk_pack, blob_hash};
    use super::*;
    use std::fs;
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
}
