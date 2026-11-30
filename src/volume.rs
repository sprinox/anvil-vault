//! V3 packs contain the only copy of encoded objects. Published lengths protect old
//! generations while writers append. The catalog is the commit point, including for GC.
use crate::{
    codec::Frame,
    store::{self, Key},
    tree,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const LIMIT: u64 = 64 << 20;
const HEADER: usize = 70;
const CURRENT: &str = "CURRENT.avc";
const MAGIC: &[u8; 8] = b"AVCAT3N1";
const MAX_CATALOG: usize = 256 << 20;
fn root(db: &Connection) -> Result<&Path> {
    Path::new(db.path().context("missing index path")?)
        .parent()
        .context("missing repository path")
}
fn pack_path(root: &Path, id: i64) -> PathBuf {
    root.join("packs").join(format!("{id:016x}.avp"))
}

// Fixed-width and little-endian. The checksum covers framing, identity and encoded bytes.
struct Record {
    id: i64,
    key: Key,
    kind: u8,
    size: usize,
    frame: Frame,
}
fn header(id: i64, key: Key, kind: u8, size: usize, f: &Frame) -> Result<[u8; HEADER]> {
    let mut h = [0; HEADER];
    h[..8].copy_from_slice(&id.to_le_bytes());
    h[8..40].copy_from_slice(&key);
    h[40] = kind;
    h[41] = f.tag;
    for (i, value) in [size, f.inner, f.bytes.len()].into_iter().enumerate() {
        h[42 + 4 * i..46 + 4 * i].copy_from_slice(&u32::try_from(value)?.to_le_bytes());
    }
    let mut digest = blake3::Hasher::new();
    digest.update(&h[..54]);
    digest.update(&f.bytes);
    h[54..].copy_from_slice(&digest.finalize().as_bytes()[..16]);
    Ok(h)
}
fn record(file: &mut File, available: u64) -> Result<Record> {
    ensure!(available >= HEADER as u64, "incomplete pack header");
    let mut h = [0; HEADER];
    file.read_exact(&mut h)?;
    let id = i64::from_le_bytes(h[..8].try_into()?);
    let key = h[8..40].try_into()?;
    let (kind, tag) = (h[40], h[41]);
    let word = |n: usize| u32::from_le_bytes(h[n..n + 4].try_into().unwrap()) as usize;
    let (size, inner, len) = (word(42), word(46), word(50));
    let max = if kind == tree::DATA && (9..=14).contains(&tag) {
        crate::region::MAX_REGION
    } else {
        crate::codec::BLOCK
    };
    ensure!(
        id > 0
            && kind <= tree::DIR_INDEX
            && size <= max
            && len <= max
            && inner <= crate::region::MAX_WIRE
            && (HEADER + len) as u64 <= available,
        "invalid pack frame bounds"
    );
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    let frame = Frame { tag, inner, bytes };
    ensure!(
        header(id, key, kind, size, &frame)? == h,
        "damaged pack frame for object {id}"
    );
    Ok(Record {
        id,
        key,
        kind,
        size,
        frame,
    })
}

fn place(
    db: &Connection,
    id: i64,
    key: Key,
    kind: u8,
    size: usize,
    f: &Frame,
    avoid: Option<i64>,
) -> Result<(i64, u64)> {
    let head = header(id, key, kind, size, f)?;
    let need = (HEADER + f.bytes.len()) as u64;
    let last: Option<(i64, u64)> = db
        .prepare_cached("SELECT id,bytes FROM packs ORDER BY id DESC LIMIT 1")?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (pack, pos, mut file) = if let Some((pack, pos)) =
        last.filter(|(p, n)| Some(*p) != avoid && n.checked_add(need).is_some_and(|n| n <= LIMIT))
    {
        let file = OpenOptions::new()
            .append(true)
            .open(pack_path(root(db)?, pack))?;
        ensure!(
            file.metadata()?.len() == pos,
            "pack {pack} length differs from index; run compact to discard interrupted writes"
        );
        (pack, pos, file)
    } else {
        let mut pack: i64 = db.query_one(
            "SELECT coalesce(max(seq),0) FROM sqlite_sequence WHERE name='packs'",
            [],
            |r| r.get(0),
        )?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = loop {
            pack = pack.checked_add(1).context("pack number exhausted")?;
            match opts.open(pack_path(root(db)?, pack)) {
                Ok(f) => break f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        db.execute("INSERT INTO packs VALUES(?,0)", [pack])?;
        (pack, 0, file)
    };
    let writes = crate::metrics::time(&crate::metrics::PACK_WRITE_US);
    file.write_all(&head)?;
    file.write_all(&f.bytes)?;
    drop(writes);
    db.prepare_cached("UPDATE packs SET bytes=? WHERE id=?")?
        .execute(params![pos + need, pack])?;
    db.execute_batch("CREATE TEMP TABLE IF NOT EXISTS dirty_packs(id INTEGER PRIMARY KEY)")?;
    db.prepare_cached("INSERT OR IGNORE INTO dirty_packs VALUES(?)")?
        .execute([pack])?;
    Ok((pack, pos))
}
pub fn append(db: &Connection, id: i64, key: Key, kind: u8, size: usize, f: &Frame) -> Result<()> {
    let (pack, pos) = place(db, id, key, kind, size, f, None)?;
    index_frame(db, id, key, size, f, pack, pos)
}
fn index_frame(
    db: &Connection,
    id: i64,
    key: Key,
    size: usize,
    f: &Frame,
    pack: i64,
    pos: u64,
) -> Result<()> {
    db.prepare_cached("INSERT INTO frames VALUES(?,?,?,?,?,?,?,?,?)")?
        .execute(params![
            id,
            size,
            f.tag,
            f.inner,
            store::frame_seal(&key, size, f),
            pack,
            pos,
            f.bytes.len(),
            f.base()?
        ])?;
    Ok(())
}
// SQL 先约束卷的已提交边界，再将索引与磁盘上独立解析的记录逐项核对。
struct FrameIndex {
    id: i64,
    kind: u8,
    size: usize,
    tag: u8,
    inner: usize,
    seal: Key,
    pack: i64,
    pos: u64,
    len: usize,
    base: Option<Key>,
}
pub fn read(db: &Connection, key: &Key) -> Result<(u8, usize, Frame, Key)> {
    let sql = "SELECT id,kind,size,codec,inner_size,seal,pack,pos,len,base
               FROM objects JOIN frames USING(id) WHERE key=?1 AND len>=0 AND pos>=0
               AND pos<=(SELECT bytes FROM packs WHERE packs.id=frames.pack)-len-?2";
    let idx = db
        .prepare_cached(sql)?
        .query_row(params![key, HEADER], |r| {
            Ok(FrameIndex {
                id: r.get(0)?,
                kind: r.get(1)?,
                size: r.get(2)?,
                tag: r.get(3)?,
                inner: r.get(4)?,
                seal: r.get(5)?,
                pack: r.get(6)?,
                pos: r.get(7)?,
                len: r.get(8)?,
                base: r.get(9)?,
            })
        })
        .context("missing or invalid object frame")?;
    ensure!(
        idx.len <= crate::region::MAX_REGION && idx.pos < LIMIT,
        "invalid frame location"
    );
    let mut file = File::open(pack_path(root(db)?, idx.pack))
        .with_context(|| format!("open pack {}", idx.pack))?;
    file.seek(SeekFrom::Start(idx.pos))?;
    let r = record(&mut file, (HEADER + idx.len) as u64)
        .with_context(|| format!("pack {} offset {}", idx.pack, idx.pos))?;
    ensure!(
        r.id == idx.id
            && r.key == *key
            && r.kind == idx.kind
            && r.size == idx.size
            && r.frame.tag == idx.tag
            && r.frame.inner == idx.inner
            && r.frame.bytes.len() == idx.len
            && r.frame.base()? == idx.base
            && store::frame_seal(key, r.size, &r.frame) == idx.seal,
        "damaged stored frame"
    );
    Ok((r.kind, r.size, r.frame, idx.seal))
}

#[derive(Default, Serialize, Deserialize, PartialEq, Debug)]
struct Catalog {
    packs: Vec<(i64, u64)>,
    snapshots: Vec<(i64, i64, Key, String, String)>,
    receipts: Vec<(String, String)>,
    seq: Vec<(String, i64)>,
}
fn rows<T>(
    db: &Connection,
    sql: &str,
    mut map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    Ok(db
        .prepare(sql)?
        .query_map([], |r| map(r))?
        .collect::<rusqlite::Result<_>>()?)
}
impl Catalog {
    fn collect(db: &Connection) -> Result<Self> {
        let mut snapshots = vec![];
        let mut st = db.prepare(
            "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots ORDER BY id",
        )?;
        let mut rs = st.query([])?;
        while let Some(r) = rs.next()? {
            let s = store::checked_snapshot(r)?;
            snapshots.push((
                s.id,
                s.created,
                s.root,
                s.metadata.kind.as_str().to_owned(),
                s.metadata.note,
            ));
        }
        Ok(Self {
            snapshots,
            packs: rows(db, "SELECT id,bytes FROM packs ORDER BY id", |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?,
            receipts: rows(db, "SELECT * FROM service_receipts ORDER BY request", |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?,
            seq: rows(
                db,
                "SELECT name,seq FROM sqlite_sequence WHERE name IN ('objects','snapshots','packs') ORDER BY name",
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?,
        })
    }
    fn load(root: &Path) -> Result<Self> {
        Self::load_file(&root.join(CURRENT))
    }
    fn load_file(path: &Path) -> Result<Self> {
        let mut file = File::open(path).context("open v3 catalog")?;
        ensure!(
            file.metadata()?.len() <= MAX_CATALOG as u64 + 40,
            "oversized catalog"
        );
        let mut h = [0; 40];
        file.read_exact(&mut h)?;
        let mut compressed = vec![];
        file.read_to_end(&mut compressed)?;
        ensure!(&h[..8] == MAGIC, "unsupported catalog format");
        ensure!(
            h[8..] == *blake3::hash(&compressed).as_bytes(),
            "damaged v3 catalog"
        );
        use bincode::Options as _;
        let raw = zstd::bulk::decompress(
            &compressed,
            zstd::zstd_safe::get_frame_content_size(&compressed)
                .ok()
                .flatten()
                .filter(|v| *v <= MAX_CATALOG as u64)
                .context("invalid catalog size")? as usize,
        )?;
        Ok(bincode::DefaultOptions::new()
            .with_limit(MAX_CATALOG as u64)
            .reject_trailing_bytes()
            .deserialize(&raw)?)
    }
    fn stage(&self, root: &Path) -> Result<tempfile::TempPath> {
        use bincode::Options as _;
        let bytes = bincode::DefaultOptions::new()
            .with_limit((MAX_CATALOG - 1024) as u64)
            .serialize(self)?;
        let compressed = zstd::bulk::compress(&bytes, 1)?;
        ensure!(compressed.len() <= MAX_CATALOG, "catalog too large");
        let mut file = tempfile::Builder::new()
            .prefix(".av-stage-")
            .tempfile_in(root)?;
        file.write_all(MAGIC)?;
        file.write_all(blake3::hash(&compressed).as_bytes())?;
        file.write_all(&compressed)?;
        file.as_file().sync_all()?;
        Ok(file.into_temp_path())
    }
}
pub fn check_catalog(db: &Connection) -> Result<()> {
    ensure!(
        Catalog::collect(db)? == Catalog::load(root(db)?)?,
        "index and catalog disagree; run rebuild-index"
    );
    Ok(())
}

pub(crate) fn check_mirror(repo: &Path) -> Result<()> {
    ensure!(
        Catalog::load_file(&repo.join("MIRROR.avc"))? == Catalog::load(repo)?,
        "stale metadata mirror"
    );
    Ok(())
}

// 调用者持有仓库写锁。只从已与索引对齐的 CURRENT 重建镜像，不改动发布点或分卷。
pub(crate) fn repair_mirror(db: &Connection) -> Result<()> {
    let repo = root(db)?;
    let cat = Catalog::load(repo)?;
    ensure!(
        cat == Catalog::collect(db)?,
        "index and catalog disagree; run rebuild-index"
    );
    let mirror = cat.stage(repo)?;
    replace(&mirror, &repo.join("MIRROR.avc"))
}
pub(crate) fn replace(from: &Path, to: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let wide = |p: &Path| {
            p.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        // Both UTF-16 buffers live through the syscall. Paths come from the filesystem.
        #[allow(unsafe_code)]
        if unsafe {
            MoveFileExW(
                wide(from).as_ptr(),
                wide(to).as_ptr(),
                MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)?;
        crate::restore::sync_directory(to.parent().unwrap())?;
    }
    Ok(())
}
pub fn commit(tx: Transaction<'_>) -> Result<()> {
    commit_checked(tx, |_| Ok(()))
}

pub(crate) fn commit_checked(
    tx: Transaction<'_>,
    check: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    let root = root(&tx)?.to_owned();
    tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS dirty_packs(id INTEGER PRIMARY KEY)")?;
    for id in rows(&tx, "SELECT id FROM dirty_packs", |r| r.get::<_, i64>(0))? {
        OpenOptions::new()
            .write(true)
            .open(pack_path(&root, id))?
            .sync_all()?;
    }
    crate::restore::sync_directory(&root.join("packs"))?;
    tx.execute("DELETE FROM dirty_packs", [])?;
    let tmp = Catalog::collect(&tx)?.stage(&root)?;
    let mirror = tempfile::Builder::new()
        .prefix(".av-stage-")
        .tempfile_in(&root)?
        .into_temp_path();
    fs::copy(&tmp, &mirror)?;
    OpenOptions::new().write(true).open(&mirror)?.sync_all()?;
    // 分卷和两份待发布目录均已落盘。SQLite 先提交，CURRENT 替换成功才发布新一代。
    check(&tx)?; // 在线源最终复核：任何失败都不能提交快照或成功回执。
    checkpoint("before-index");
    tx.commit()?;
    checkpoint("after-index");
    replace(&tmp, &root.join(CURRENT))
        .context("publishing catalog; reopen and rebuild index if required")?;
    checkpoint("after-current");
    replace(&mirror, &root.join("MIRROR.avc"))
        .context("published catalog; metadata mirror update failed")
}

// Only discard bytes outside the committed inventory. The caller owns vault.lock
// exclusively. Verify every required prefix exists before removing anything.
fn clean_unpublished(repo: &Path, cat: &Catalog) -> Result<()> {
    ensure!(
        crate::backup::metadata(&repo.join("packs"))?.is_dir(),
        "invalid pack directory"
    );
    let live: std::collections::BTreeMap<_, _> = cat.packs.iter().copied().collect();
    for (&id, &length) in &live {
        let meta = crate::backup::metadata(&pack_path(repo, id))?;
        ensure!(
            meta.is_file() && meta.len() >= length,
            "short or missing published pack {id}"
        );
    }
    for entry in fs::read_dir(repo.join("packs"))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name
            .strip_suffix(".avp")
            .and_then(|s| i64::from_str_radix(s, 16).ok())
        else {
            continue;
        };
        if id <= 0 || name != format!("{id:016x}.avp") {
            continue;
        }
        let path = entry.path();
        ensure!(
            crate::backup::metadata(&path)?.is_file(),
            "unexpected pack file type"
        );
        if let Some(&length) = live.get(&id) {
            if fs::metadata(&path)?.len() > length {
                let f = OpenOptions::new().write(true).open(path)?;
                f.set_len(length)?;
                f.sync_all()?;
            }
        } else {
            fs::remove_file(path)?;
        }
    }
    for entry in fs::read_dir(repo)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(".av-stage-") || name.starts_with(".rebuild-"))
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(crate) fn discard_unpublished(db: &Connection) -> Result<()> {
    let repo = root(db)?;
    let cat = Catalog::load(repo)?;
    ensure!(
        db.is_autocommit() && cat == Catalog::collect(db)?,
        "cannot reclaim: index and published catalog must agree"
    );
    clean_unpublished(repo, &cat)
}
pub fn finish_delete(tx: Transaction<'_>) -> Result<()> {
    tx.execute(
        "DELETE FROM packs WHERE NOT EXISTS(SELECT 1 FROM frames WHERE pack=packs.id)",
        [],
    )?;
    let repo = root(&tx)?.to_owned();
    commit(tx)?;
    clean_unpublished(&repo, &Catalog::load(&repo)?)
        .context("deletion committed; retry compact to reclaim space")
}
fn reclaim_mixed(db: &mut Connection) -> Result<()> {
    let candidates = db
        .prepare(
            "SELECT p.id FROM packs p LEFT JOIN frames f ON p.id=f.pack
                  GROUP BY p.id HAVING p.bytes<>coalesce(sum(f.len+?1),0) ORDER BY p.id",
        )?
        .query_map([HEADER], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for old in candidates {
        let tx = db.transaction()?;
        // 按旧卷偏移逐帧搬运，更新索引后回读新位置。CURRENT 提交前旧卷仍须完整保留。
        let mut cursor = -1i64;
        loop {
            let item = tx
                .prepare_cached(
                    "SELECT f.id,o.key,f.pos FROM frames f JOIN objects o USING(id)
                 WHERE pack=? AND pos>? ORDER BY pos LIMIT 1",
                )?
                .query_row(params![old, cursor], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Key>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .optional()?;
            let Some((id, key, pos)) = item else { break };
            cursor = pos;
            let (kind, size, frame, _) = read(&tx, &key)?;
            let (pack, offset) = place(&tx, id, key, kind, size, &frame, Some(old))?;
            tx.prepare_cached("UPDATE frames SET pack=?,pos=? WHERE id=?")?
                .execute(params![pack, offset, id])?;
            read(&tx, &key).context("verifying relocated frame before retiring its source pack")?;
        }
        tx.execute("DELETE FROM packs WHERE id=?", [old])?;
        checkpoint("before-repack-publish");
        commit(tx)?;
        checkpoint("before-old-pack-unlink");
        fs::remove_file(pack_path(root(db)?, old))
            .context("repack committed; retry compact to remove old volume")?;
    }
    Ok(())
}
pub fn compact(db: &mut Connection) -> Result<()> {
    check_catalog(db)?;
    let tx = db.transaction()?;
    crate::maintenance::audit_references(&tx)?;
    tx.commit()?;
    clean_unpublished(root(db)?, &Catalog::load(root(db)?)?)?;
    reclaim_mixed(db)?;
    db.execute_batch("VACUUM")?;
    Ok(())
}
pub fn space(db: &Connection) -> Result<String> {
    // 已发布分卷的逻辑字节，不包含未发布尾部、文件系统占用块或 VACUUM 所需空间。
    let (mixed, dead, live): (u64, u64, u64) = db.query_one(
        "SELECT count(*),coalesce(sum(bytes-live),0),coalesce(sum(live),0) FROM
         (SELECT p.bytes,coalesce(sum(f.len+?1),0) AS live FROM packs p LEFT JOIN frames f ON f.pack=p.id GROUP BY p.id) WHERE live<bytes",
        [HEADER], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    Ok(format!(
        "mixed_packs={mixed} reclaimable_pack_bytes={dead} relocation_headroom_bytes={}",
        live.min(LIMIT)
    ))
}

// 巡检与无索引重建必须用同一个物理帧读取器，不能跳过已删除对象的帧。
fn visit_pack(
    repo: &Path,
    pack: i64,
    limit: u64,
    mut visit: impl FnMut(u64, Record) -> Result<()>,
) -> Result<()> {
    ensure!(
        pack > 0 && (1..=LIMIT).contains(&limit),
        "invalid pack descriptor"
    );
    let mut file =
        File::open(pack_path(repo, pack)).with_context(|| format!("open pack {pack}"))?;
    let mut pos = 0;
    while pos < limit {
        let r =
            record(&mut file, limit - pos).with_context(|| format!("pack {pack} offset {pos}"))?;
        let next = pos + (HEADER + r.frame.bytes.len()) as u64;
        visit(pos, r)?;
        pos = next;
    }
    Ok(())
}
pub fn scrub(db: &Connection) -> Result<String> {
    let repo = root(db)?;
    let cat = Catalog::load(repo)?;
    let mut frames = 0u64;
    for &(id, length) in &cat.packs {
        visit_pack(repo, id, length, |_, _| {
            frames += 1;
            Ok(())
        })?;
    }
    Ok(format!(
        "packs={} physical_frames={frames}",
        cat.packs.len()
    ))
}
fn scan_packs(tx: &Connection, repo: &Path, cat: &Catalog) -> Result<()> {
    for &(pack, limit) in &cat.packs {
        tx.execute("INSERT INTO packs VALUES(?,?)", params![pack, limit])?;
        visit_pack(repo, pack, limit, |pos, r| {
            // A deleted key may have been written again before an interrupted GC.
            let previous = tx
                .prepare_cached("SELECT id FROM objects WHERE key=?")?
                .query_row([r.key], |r| r.get::<_, i64>(0))
                .optional()?;
            if previous.is_none_or(|id| id < r.id) {
                if let Some(id) = previous {
                    tx.execute("DELETE FROM objects WHERE id=?", [id])?;
                }
                tx.prepare_cached("INSERT INTO objects(id,key,kind,refs) VALUES(?,?,?,0)")?
                    .execute(params![r.id, r.key, r.kind])?;
                index_frame(tx, r.id, r.key, r.size, &r.frame, pack, pos)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}
fn restore_metadata(tx: &Connection, cat: &Catalog) -> Result<()> {
    for (id, created, key, kind, note) in &cat.snapshots {
        let m = store::SnapshotMetadata::new(store::SnapshotKind::parse(kind)?, note.clone())?;
        tx.execute("INSERT INTO snapshots(id,created,root,kind,note,seal,metadata_seal) VALUES(?,?,?,?,?,?,?)",params![id,created,key,kind,note,store::snapshot_seal(*id,*created,key),store::metadata_seal(*id,*created,key,&m)])?;
        store::adjust(tx, key, 1)?;
    }
    for (s, v) in &cat.receipts {
        store::receipt(tx, s, v)?;
    }
    for (s, n) in &cat.seq {
        ensure!(
            matches!(s.as_str(), "snapshots" | "objects" | "packs") && *n >= 0,
            "invalid sequence in catalog"
        );
        tx.execute("DELETE FROM sqlite_sequence WHERE name=?", [s])?;
        tx.execute(
            "INSERT INTO sqlite_sequence(name,seq) VALUES(?,?)",
            params![s, n],
        )?;
    }
    // 创建对象时依赖已存在，因此每条边均指向更小的 ID。从根按 ID 倒序访问一次，
    // 即可累计所有直接入边，包括原快照已删除、但仍用于恢复后续版本的差分父对象。
    let mut end = i64::MAX;
    loop {
        let next = tx
            .prepare_cached(
                "SELECT id,key,kind FROM objects WHERE id<? AND refs>0 ORDER BY id DESC LIMIT 1",
            )?
            .query_row([end], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Key>(1)?, r.get::<_, u8>(2)?))
            })
            .optional()?;
        let Some((id, key, kind)) = next else { break };
        end = id;
        let visit = |child: Key| -> Result<()> {
            ensure!(
                tx.prepare_cached("UPDATE objects SET refs=refs+1 WHERE key=? AND id<?")?
                    .execute(params![child, id])?
                    == 1,
                "invalid object order or missing dependency"
            );
            Ok(())
        };
        if kind == tree::DATA {
            let base: Option<Key> =
                tx.query_one("SELECT base FROM frames WHERE id=?", [id], |r| r.get(0))?;
            if let Some(k) = base {
                visit(k)?;
            }
        } else {
            let (_, bytes) = store::load(tx, &key)?;
            tree::children(&bytes, kind, |_, k| visit(k))?;
        }
    }
    tx.execute("DELETE FROM objects WHERE refs=0", [])?;
    Ok(())
}
pub fn rebuild(repo: &Path) -> Result<()> {
    store::check_index_header(repo)?;
    let cat = match Catalog::load(repo) {
        Ok(cat) => cat,
        Err(primary) => {
            // During publication MIRROR can lag. Require independent confirmation
            // from the index, or fail closed rather than reviving a deletion.
            let mirror = Catalog::load_file(&repo.join("MIRROR.avc")).context(primary)?;
            let index = Connection::open_with_flags(
                repo.join("vault.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            ensure!(
                Catalog::collect(&index)? == mirror,
                "mirror generation cannot be confirmed by the index"
            );
            mirror
        }
    };
    let temp = tempfile::Builder::new()
        .prefix(".rebuild-")
        .tempfile_in(repo)?
        .into_temp_path();
    let mut db = Connection::open(&temp)?;
    store::initialize_index(&mut db)?;
    let tx = db.transaction()?;
    scan_packs(&tx, repo, &cat)?;
    restore_metadata(&tx, &cat)?;
    tx.commit()?;
    crate::maintenance::verify(&mut db)?;
    ensure!(
        Catalog::collect(&db)? == cat,
        "reconstructed catalog differs"
    );
    drop(db);
    OpenOptions::new().write(true).open(&temp)?.sync_all()?;
    // A hot journal belongs to the discarded cache. Never let SQLite replay it
    // onto the rebuilt index. No live readers or writers may hold vault.lock.
    for suffix in ["-journal", "-wal", "-shm"] {
        let path = repo.join(format!("vault.db{suffix}"));
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
    }
    replace(&temp, &repo.join("vault.db"))?;
    let primary = cat.stage(repo)?;
    replace(&primary, &repo.join(CURRENT))?;
    let mirror = cat.stage(repo)?;
    replace(&mirror, &repo.join("MIRROR.avc"))?;
    clean_unpublished(repo, &cat)
}

fn checkpoint(_point: &str) {
    #[cfg(test)]
    if std::env::var("ANVIL_TEST_VOLUME_EXIT").as_deref() == Ok(_point) {
        std::process::exit(87);
    }
}
#[cfg(test)]
pub(crate) fn replace_for_test(db: &Connection, key: Key, size: usize, f: &Frame) -> Result<()> {
    let (id, kind) = db.query_one("SELECT id,kind FROM objects WHERE key=?", [key], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    db.execute("DELETE FROM frames WHERE id=?", [id])?;
    append(db, id, key, kind, size, f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backup, codec::Options, maintenance, restore};
    #[test]
    fn retry_reclaims_only_unpublished_packs_and_tails() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let world = tmp.path().join("world");
        fs::create_dir(&world)?;
        fs::write(world.join("save"), b"published")?;
        store::init(&repo)?;
        let mut db = store::open(&repo)?;
        let first = pack_path(&repo, 1);
        fs::write(&first, b"failed first import")?;
        backup::run(&mut db, &repo, &world, Options::default())?;
        let original = fs::read(&first)?;
        let other = pack_path(&repo, 2);
        for n in 2..=4 {
            let tx = db.transaction()?;
            let f = Frame::encode(b"orphan", false, Options::default())?;
            // 强制走与满卷相同的新卷分配分支，然后让 SQLite 回滚。
            place(&tx, 100, [1; 32], tree::DATA, 6, &f, None)?;
            place(&tx, 101, [2; 32], tree::DATA, 6, &f, Some(1))?;
            tx.rollback()?;
            assert!(other.exists());
            assert_eq!(backup::run(&mut db, &repo, &world, Options::default())?, n);
            assert!(!other.exists());
            assert_eq!(fs::read(&first)?, original);
        }
        let out = tmp.path().join("out");
        restore::run(&mut db, &repo, 1, &out)?;
        assert_eq!(fs::read(out.join("save"))?, b"published");
        fs::write(&other, b"do not remove")?;
        db.execute("UPDATE packs SET bytes=bytes-1", [])?;
        assert!(discard_unpublished(&db).is_err());
        assert_eq!(fs::read(&other)?, b"do not remove");
        assert_eq!(fs::read(&first)?, original);
        Ok(())
    }
    #[test]
    fn crash_child() -> Result<()> {
        let Some(path) = std::env::var_os("ANVIL_VOLUME_TEST_REPO") else {
            return Ok(());
        };
        let repo = PathBuf::from(path);
        let mut db = store::open(&repo)?;
        maintenance::delete_request(&mut db, 2, 2, Some("instance:delete"))?;
        compact(&mut db)?;
        anyhow::bail!("fault injection did not fire")
    }
    #[test]
    fn deleted_snapshot_and_receipt_follow_publication_through_rebuild() -> Result<()> {
        for (point, keep_second) in [
            ("before-index", true),
            ("after-index", true),
            ("after-current", false),
            ("before-repack-publish", false),
            ("before-old-pack-unlink", false),
        ] {
            let tmp = tempfile::tempdir()?;
            let repo = tmp.path().join("repo");
            let world = tmp.path().join("world");
            fs::create_dir(&world)?;
            fs::write(world.join("pretend.mca"), b"not a region")?;
            store::init(&repo)?;
            let mut db = store::open(&repo)?;
            backup::run(&mut db, &repo, &world, Options::default())?;
            let damaged = vec![0xff; 12_288];
            fs::write(world.join("broken.MCA"), &damaged)?;
            backup::run(&mut db, &repo, &world, Options::default())?;
            drop(db);
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "volume::tests::crash_child"])
                .env("ANVIL_VOLUME_TEST_REPO", &repo)
                .env("ANVIL_TEST_VOLUME_EXIT", point)
                .output()?;
            assert_eq!(result.status.code(), Some(87), "{result:?}");
            fs::write(
                repo.join("vault.db"),
                b"corrupt index independently of the interrupted operation",
            )?;
            rebuild(&repo)?;
            let mut db = store::open(&repo)?;
            assert_eq!(
                maintenance::verify(&mut db)?.0,
                if keep_second { 2 } else { 1 },
                "{point}"
            );
            assert_eq!(
                db.prepare("SELECT 1 FROM service_receipts WHERE request='instance:delete'")?
                    .exists([])?,
                !keep_second
            );
            let out = tmp.path().join("out");
            restore::run(&mut db, &repo, if keep_second { 2 } else { 1 }, &out)?;
            assert_eq!(fs::read(out.join("pretend.mca"))?, b"not a region");
            if keep_second {
                assert_eq!(fs::read(out.join("broken.MCA"))?, damaged);
            } else {
                assert!(!out.join("broken.MCA").exists());
            }
            compact(&mut db)?;
            assert_eq!(backup::run(&mut db, &repo, &world, Options::default())?, 3);
        }
        Ok(())
    }
    #[test]
    fn corrupted_catalog_requires_independent_confirmation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        store::init(&repo)?;
        let empty = fs::read(repo.join("MIRROR.avc"))?;
        let world = tmp.path().join("world");
        fs::create_dir(&world)?;
        backup::run(&mut store::open(&repo)?, &repo, &world, Options::default())?;
        fs::write(repo.join(CURRENT), b"damaged")?;
        rebuild(&repo)?;
        fs::write(repo.join(CURRENT), b"damaged")?;
        fs::write(repo.join("MIRROR.avc"), empty)?;
        assert!(rebuild(&repo).is_err());
        assert_eq!(fs::read(repo.join(CURRENT))?, b"damaged");
        Ok(())
    }
    #[test]
    fn missing_index_preserves_native_metadata_and_deleted_id_high_water() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        store::init(&repo)?;
        let mut db = store::open(&repo)?;
        let tx = db.transaction()?;
        let root = store::put_page(&tx, tree::DIR, &[], Options::default())?;
        for id in 1..=2 {
            let m =
                store::SnapshotMetadata::new(store::SnapshotKind::Imported, format!("备注 {id}"))?;
            store::publish_at_with_metadata(&tx, root, 100 + id, &m)?;
        }
        commit(tx)?;
        maintenance::delete(&mut db, 2, 2)?;
        drop(db);
        fs::remove_file(repo.join("vault.db"))?;
        rebuild(&repo)?;
        let db = store::open(&repo)?;
        assert!(store::snapshot_info(&db, 2).is_err());
        assert_eq!(
            db.query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='snapshots'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            2
        );
        let s = store::snapshot_info(&db, 1)?;
        assert_eq!(
            (
                s.created,
                s.metadata.note.as_str(),
                s.metadata.kind.as_str()
            ),
            (101, "备注 1", "imported")
        );
        Ok(())
    }
}
