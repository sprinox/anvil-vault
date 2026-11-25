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

fn metadata(path: &Path) -> Result<Metadata> {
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
fn scan(db: &Connection, root: &Path, rel: &Path, parent: i64, depth: usize) -> Result<u64> {
    ensure!(depth <= 128, "directory nesting exceeds 128");
    let name = rel.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if depth != 0 {
        tree::valid_name(name)?;
    }
    let path = root.join(rel);
    let m = metadata(&path)?;
    db.prepare_cached("INSERT INTO scan(parent,name,rel,dir,size,mtime) VALUES(?,?,?,?,?,?)")?
        .execute(params![
            parent,
            name,
            rel.to_str().context("non-UTF-8 path")?,
            m.is_dir(),
            m.len(),
            stamp(&m)?
        ])?;
    let id = db.last_insert_rowid();
    if m.is_file() {
        return Ok(m.len());
    }
    let mut size = 0u64;
    for ent in fs::read_dir(path)? {
        let ent = ent?;
        size = size
            .checked_add(scan(db, root, &rel.join(ent.file_name()), id, depth + 1)?)
            .context("source too large")?;
    }
    Ok(size)
}
fn file(
    db: &Connection,
    path: &Path,
    rel: &str,
    size: u64,
    mtime: i64,
    cfg: Options,
) -> Result<Key> {
    let mut src = File::open(path)?;
    let meta = src.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == size && stamp(&meta)? == mtime,
        "source changed"
    );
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
            src.read_exact(&mut raw)?;
            remaining -= n as u64;
            let key = store::digest(DATA, &raw);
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
                old.map(|old| store::anchor(db, &old)).transpose()?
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
    ensure!(
        src.read(&mut extra)? == 0 && stamp(&src.metadata()?)? == mtime,
        "source changed during backup"
    );
    if let Some(key) = lone {
        Ok(key)
    } else {
        pages.finish(db)
    }
}
pub fn run(db: &mut Connection, repo: &Path, src: &Path, cfg: Options) -> Result<i64> {
    ensure!(metadata(src)?.is_dir(), "source must be a directory");
    let src = src.canonicalize()?;
    let repo = repo.canonicalize()?;
    ensure!(
        !repo.starts_with(&src) && !src.starts_with(&repo),
        "source and repository must be disjoint"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch("CREATE TEMP TABLE prior(pos INTEGER PRIMARY KEY,key BLOB); CREATE TEMP TABLE scan(id INTEGER PRIMARY KEY,parent INTEGER,name TEXT,rel TEXT,dir INTEGER,size INTEGER,mtime INTEGER,node BLOB);CREATE UNIQUE INDEX temp.by_name ON scan(parent,name);")?;
    let bytes = scan(&tx, &src, Path::new(""), 0, 0)?;
    let cfg = cfg.fit(bytes);
    {
        let mut files = tx.prepare("SELECT id,rel,size,mtime FROM scan WHERE dir=0 ORDER BY id")?;
        let mut rows = files.query([])?;
        while let Some(r) = rows.next()? {
            let rel: String = r.get(1)?;
            let path = src.join(&rel);
            let key = file(&tx, &path, &rel, r.get(2)?, r.get(3)?, cfg)
                .with_context(|| path.display().to_string())?;
            tx.prepare_cached("UPDATE scan SET node=? WHERE id=?")?
                .execute(params![key, r.get::<_, i64>(0)?])?;
        }
    }
    {
        let mut dirs = tx.prepare("SELECT id,rel,mtime FROM scan WHERE dir=1 ORDER BY id DESC")?;
        let mut rows = dirs.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let path = src.join(r.get::<_, String>(1)?);
            let m = metadata(&path)?;
            ensure!(
                m.is_dir() && stamp(&m)? == r.get::<_, i64>(2)?,
                "directory changed: {}",
                path.display()
            );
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
    let id = store::publish(&tx, root)?;
    tx.execute_batch("DELETE FROM hints; INSERT INTO hints SELECT rel,node FROM scan WHERE dir=0 AND lower(substr(name,-4))='.mca'; DROP TABLE temp.scan; DROP TABLE temp.prior;")?;
    tx.commit()?;
    Ok(id)
}
pub fn absent(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Ok(_) => anyhow::bail!("destination already exists: {}", p.display()),
        Err(e) => Err(e.into()),
    }
}
