use crate::{
    store::{self, Key},
    tree::{self, DATA, DIR, DIR_INDEX},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub fn snapshots(
    db: &Connection,
    lo: i64,
    hi: i64,
    mut visit: impl FnMut(i64, i64, Key) -> Result<()>,
) -> Result<()> {
    let mut s = db.prepare(
        "SELECT id,created,root,seal FROM snapshots WHERE id BETWEEN ? AND ? ORDER BY id",
    )?;
    let mut rows = s.query([lo, hi])?;
    while let Some(r) = rows.next()? {
        let id = r.get(0)?;
        let ts = r.get(1)?;
        let root = store::checked_snapshot(id, ts, r.get(2)?, r.get(3)?)?;
        visit(id, ts, root)?;
    }
    Ok(())
}
pub fn delete(db: &mut Connection, lo: i64, hi: i64) -> Result<usize> {
    ensure!(lo > 0 && hi >= lo, "invalid inclusive range");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    snapshots(&tx, lo, hi, |_, _, _| Ok(()))?;
    tx.execute_batch("CREATE TEMP TABLE removed(root BLOB PRIMARY KEY, n INTEGER) WITHOUT ROWID;")?;
    tx.execute("INSERT INTO removed SELECT root,count(*) FROM snapshots WHERE id BETWEEN ? AND ? GROUP BY root",[lo,hi])?;
    let count = tx.execute("DELETE FROM snapshots WHERE id BETWEEN ? AND ?", [lo, hi])?;
    ensure!(count > 0, "no matching snapshot");
    {
        let mut removed = tx.prepare("SELECT root,n FROM removed")?;
        let mut roots = removed.query([])?;
        while let Some(row) = roots.next()? {
            store::adjust(&tx, &row.get(0)?, -row.get::<_, i64>(1)?)?;
        }
    }
    tx.execute_batch("DROP TABLE removed")?;
    loop {
        let item: Option<(i64, Key, u8)> = tx
            .prepare_cached("SELECT id,key,kind FROM objects WHERE refs=0 ORDER BY id LIMIT 1")?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((id, key, kind)) = item else { break };
        if kind == DATA {
            let is_delta = tx
                .prepare_cached("SELECT 1 FROM frames WHERE id=? AND codec=8")?
                .exists([id])?;
            if is_delta {
                let (_, _, frame) = store::stored(&tx, &key)?;
                store::adjust(&tx, &frame.base()?.context("missing base")?, -1)?;
            }
        } else {
            let (_, page) = store::load(&tx, &key)?;
            tree::children(&page, kind, |_, child| store::adjust(&tx, &child, -1))?;
        }
        tx.prepare_cached("DELETE FROM objects WHERE id=?")?
            .execute([id])?;
    }
    tx.commit()?;
    Ok(count)
}
pub fn verify(db: &mut Connection) -> Result<(u64, u64)> {
    let tx = db.transaction()?;
    let integrity: String = tx.query_one("PRAGMA integrity_check", [], |r| r.get(0))?;
    ensure!(integrity == "ok", "SQLite integrity: {integrity}");
    ensure!(
        !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "broken foreign key"
    );
    tx.execute_batch("CREATE TEMP TABLE tally(id INTEGER PRIMARY KEY, n INTEGER NOT NULL);INSERT INTO tally SELECT id,0 FROM objects;")?;
    let mut objects = 0;
    let mut versions = 0;
    {
        let mut all = tx.prepare("SELECT id,key FROM objects ORDER BY id")?;
        let mut rows = all.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let key: Key = r.get(1)?;
            let (kind, bytes, dependency) =
                store::load_with_dependency(&tx, &key).with_context(|| format!("object {id}"))?;
            if kind == DATA {
                if let Some(base) = dependency {
                    ensure!(tx.prepare_cached("UPDATE tally SET n=n+1 WHERE id=(SELECT id FROM objects WHERE key=? AND id<? AND kind=0)")?.execute(params![base,id])?==1,"invalid delta base");
                }
            } else {
                tree::children(&bytes, kind, |_, child| {
                    let (cid, ck): (i64, u8) = tx
                        .prepare_cached("SELECT id,kind FROM objects WHERE key=?")?
                        .query_row([child], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    ensure!(
                        cid < id && tree::legal_edge(kind, ck),
                        "invalid object graph"
                    );
                    tx.prepare_cached("UPDATE tally SET n=n+1 WHERE id=?")?
                        .execute([cid])?;
                    Ok(())
                })?;
            }
            objects += 1;
        }
    }
    snapshots(&tx, 1, i64::MAX, |_, _, root| {
        ensure!(tx.prepare_cached("UPDATE tally SET n=n+1 WHERE id=(SELECT id FROM objects WHERE key=? AND kind IN (?,?))")?.execute(params![root,DIR,DIR_INDEX])?==1,"invalid snapshot root");
        versions += 1;
        Ok(())
    })?;
    ensure!(
        !tx.prepare("SELECT 1 FROM objects JOIN tally USING(id) WHERE refs<>n OR n=0 LIMIT 1")?
            .exists([])?,
        "reference count mismatch"
    );
    tx.execute_batch("DROP TABLE tally")?;
    tx.commit()?;
    Ok((versions, objects))
}
