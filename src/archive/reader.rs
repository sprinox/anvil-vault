//! Present validated pack metadata to the existing restore/verify engines. Payload reads are
//! bounded slices into immutable packs, not a second vault.db built on the recovery machine.
use super::*;
use rusqlite::functions::FunctionFlags;
use std::{
    io::{Seek, SeekFrom},
    sync::Mutex,
};
pub(super) fn open(root: &Path, cat: &Catalog, packs_checked: bool) -> Result<Connection> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=FILE; CREATE TABLE objects(id INTEGER PRIMARY KEY,key BLOB NOT NULL UNIQUE,refs INTEGER NOT NULL,kind INTEGER NOT NULL); CREATE TABLE locations(id INTEGER PRIMARY KEY,size INTEGER,codec INTEGER,inner_size INTEGER,seal BLOB,pack INTEGER,off INTEGER,n INTEGER); CREATE TABLE snapshots(id INTEGER PRIMARY KEY,created INTEGER,root BLOB,seal BLOB,kind TEXT,note TEXT,metadata_seal BLOB);")?;
    let root = root.canonicalize()?;
    let packs = cat.packs.clone();
    let tail = cat.tail.clone();
    let last = Mutex::new(None::<(usize, File)>);
    db.create_scalar_function(
        "pack_bytes",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
        move |ctx| {
            let i: usize = ctx.get(0)?;
            let off: usize = ctx.get(1)?;
            let n: usize = ctx.get(2)?;
            let read = || -> Result<Vec<u8>> {
                let end = off.checked_add(n).context("invalid slice")?;
                ensure!(n <= crate::region::MAX_REGION, "oversized frame");
                if i == u32::MAX as usize {
                    return Ok(tail.get(off..end).context("bad inline range")?.to_vec());
                }
                let pack = packs.get(i).context("unknown pack")?;
                ensure!(end <= pack.len as usize, "bad pack range");
                let mut file = last.lock().unwrap();
                if file.as_ref().is_none_or(|(id, _)| *id != i) {
                    let path = root.join(pack.filename());
                    if packs_checked {
                        hash_file(&path, pack.len)?;
                    } else {
                        check_pack(&root, pack)?;
                    }
                    *file = Some((i, File::open(path)?));
                }
                let f = &mut file.as_mut().unwrap().1;
                f.seek(SeekFrom::Start(off as u64))?;
                let mut bytes = vec![0; n];
                f.read_exact(&mut bytes)?;
                Ok(bytes)
            };
            read().map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
        },
    )?;
    let tx = db.transaction()?;
    {
        let mut obj = tx.prepare("INSERT INTO objects VALUES(?,?,?,?)")?;
        let mut loc = tx.prepare("INSERT INTO locations VALUES(?,?,?,?,?,?,?,?)")?;
        for e in &cat.objects {
            obj.execute(params![e.id, e.key, e.refs, e.kind])?;
            loc.execute(params![
                e.id, e.size, e.codec, e.inner, e.seal, e.pack, e.offset, e.len
            ])?;
        }
        let mut snap = tx.prepare("INSERT INTO snapshots VALUES(?,?,?,?,?,?,?)")?;
        for s in &cat.snapshots {
            snap.execute(params![
                s.id,
                s.time,
                s.root,
                s.seal,
                s.kind,
                s.note,
                s.metadata_seal
            ])?;
        }
    }
    tx.execute_batch("CREATE VIEW frames AS SELECT id,size,codec,inner_size,seal,pack_bytes(pack,off,n) AS data FROM locations;")?;
    tx.commit()?;
    Ok(db)
}
