use crate::{
    codec::{BLOCK, Frame, Options},
    tree,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub type Key = [u8; 32];
const APP_ID: i32 = 0x41564c54;
const DB: &str = "vault.db";
pub const DEFAULT_CONFIG: &str =
    "# Anvil Vault v1\ncompression=zstd\npreprocess=exact-zlib\nworkers=4\n";
const SCHEMA:&str="
 CREATE TABLE objects(id INTEGER PRIMARY KEY, key BLOB NOT NULL UNIQUE CHECK(length(key)=32), refs INTEGER NOT NULL CHECK(refs>=0), kind INTEGER NOT NULL CHECK(kind BETWEEN 0 AND 4)) STRICT;
 CREATE TABLE hints(path TEXT PRIMARY KEY, root BLOB NOT NULL) WITHOUT ROWID;
 CREATE INDEX unused ON objects(id) WHERE refs=0;
 CREATE TABLE frames(id INTEGER PRIMARY KEY REFERENCES objects(id) ON DELETE CASCADE, size INTEGER NOT NULL, codec INTEGER NOT NULL, inner_size INTEGER NOT NULL, seal BLOB NOT NULL, data BLOB NOT NULL) STRICT;
 CREATE TABLE snapshots(id INTEGER PRIMARY KEY AUTOINCREMENT, created INTEGER NOT NULL, root BLOB NOT NULL REFERENCES objects(key), seal BLOB NOT NULL) STRICT; CREATE INDEX snapshot_roots ON snapshots(root);";
pub fn init(path: &Path) -> Result<()> {
    fs::create_dir(path).context("init requires a new repository directory")?;
    fs::write(path.join("vault.conf"), DEFAULT_CONFIG)?;
    let mut db = Connection::open(path.join(DB))?;
    settings(&db)?;
    let tx = db.transaction()?;
    tx.pragma_update(None, "application_id", APP_ID)?;
    tx.pragma_update(None, "user_version", 1)?;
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
        app == APP_ID && version == 1,
        "unsupported repository format"
    );
    let journal: String = db.query_one("PRAGMA journal_mode", [], |r| r.get(0))?;
    ensure!(journal == "delete", "unexpected journal mode");
    Ok(db)
}
pub fn digest(kind: u8, raw: &[u8]) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"AV1:object");
    h.update(&[kind]);
    h.update(raw);
    *h.finalize().as_bytes()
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
             WHERE key=?1 AND length(data)<=?2";
    let (kind, size, seal, frame): (u8, usize, Key, Frame) = db
        .prepare_cached(sql)?
        .query_row(params![key, BLOCK], |r| {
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
pub fn anchor(db: &Connection, key: &Key) -> Result<(Key, Vec<u8>)> {
    let (kind, size, f) = stored(db, key)?;
    ensure!(kind == tree::DATA, "expected data anchor");
    if let Some(base) = f.base()? {
        let (kind, size, f) = stored(db, &base)?;
        ensure!(kind == tree::DATA, "expected data anchor");
        Ok((base, decode_full(&base, kind, size, f)?))
    } else {
        Ok((*key, decode_full(key, kind, size, f)?))
    }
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
    key: Key,
    kind: u8,
    size: usize,
    frame: Frame,
    anchor: Option<(Key, usize, Frame)>,
}
impl DecodeJob {
    pub fn read(db: &Connection, key: Key) -> Result<Self> {
        let (kind, size, frame) = stored(db, &key)?;
        let anchor = if let Some(base) = frame.base()? {
            ensure!(kind == tree::DATA, "delta on manifest");
            let (k, n, f) = stored(db, &base)?;
            ensure!(k == tree::DATA, "bad anchor kind");
            Some((base, n, f))
        } else {
            None
        };
        Ok(Self {
            key,
            kind,
            size,
            frame,
            anchor,
        })
    }
    pub fn decode(self) -> Result<(u8, Vec<u8>, Option<Key>)> {
        if let Some((base, n, f)) = self.anchor {
            let anchor = decode_full(&base, tree::DATA, n, f)?;
            let raw = self.frame.apply_delta(&anchor, self.size)?;
            ensure!(
                digest(self.kind, &raw) == self.key,
                "delta checksum mismatch"
            );
            Ok((self.kind, raw, Some(base)))
        } else {
            Ok((
                self.kind,
                decode_full(&self.key, self.kind, self.size, self.frame)?,
                None,
            ))
        }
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
    db.execute(
        "INSERT INTO snapshots(created,root,seal) VALUES(?,?,x'')",
        params![now, root],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "UPDATE snapshots SET seal=? WHERE id=?",
        params![snapshot_seal(id, now, &root), id],
    )?;
    adjust(db, &root, 1)?;
    Ok(id)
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
