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
        "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots WHERE id BETWEEN ? AND ? ORDER BY id",
    )?;
    let mut rows = s.query([lo, hi])?;
    while let Some(r) = rows.next()? {
        let info = store::checked_snapshot(r)?;
        visit(info.id, info.created, info.root)?;
    }
    Ok(())
}

pub fn page(
    db: &Connection,
    after: i64,
    limit: usize,
    mut visit: impl FnMut(&store::SnapshotInfo) -> Result<()>,
) -> Result<bool> {
    ensure!(
        after >= 0 && (1..=256).contains(&limit),
        "invalid snapshot page"
    );
    let mut s = db.prepare(
        "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots WHERE id>? ORDER BY id LIMIT ?",
    )?;
    let mut rows = s.query(params![after, limit as i64 + 1])?;
    let mut seen = 0usize;
    while let Some(r) = rows.next()? {
        if seen == limit {
            return Ok(true);
        }
        visit(&store::checked_snapshot(r)?)?;
        seen += 1;
    }
    Ok(false)
}
// 一页内共享清单的统计结果。DATA 只查帧原长，不需要解压 MCA 或遍历差分链。
#[derive(Clone, Copy)]
struct SizeEntry {
    kind: u8,
    files: u64,
    bytes: u64,
}
type SizeCache = std::collections::HashMap<Key, SizeEntry>;

fn size_entry(db: &Connection, key: Key, cache: &mut SizeCache) -> Result<SizeEntry> {
    // 显式栈避免深目录占满调用栈。尚未完成的页重复出现表示清单有环。
    enum Visit {
        Read(Key),
        Sum(Key, u8, Vec<Key>),
    }
    let mut stack = vec![Visit::Read(key)];
    let mut visiting = std::collections::HashSet::new();
    let mut frame =
        db.prepare_cached("SELECT kind,size FROM objects JOIN frames USING(id) WHERE key=?")?;
    while let Some(task) = stack.pop() {
        match task {
            Visit::Read(key) => {
                if cache.contains_key(&key) {
                    continue;
                }
                let (kind, bytes): (u8, u64) =
                    frame.query_row([key], |r| Ok((r.get(0)?, r.get(1)?)))?;
                if kind == DATA {
                    cache.insert(
                        key,
                        SizeEntry {
                            kind,
                            files: 1,
                            bytes,
                        },
                    );
                    continue;
                }
                ensure!(visiting.insert(key), "cyclic snapshot manifest");
                let (_, raw) = store::load(db, &key)?;
                let mut children = Vec::new();
                tree::children(&raw, kind, |_, child| {
                    children.push(child);
                    Ok(())
                })?;
                // 先处理子节点，再按每个逻辑条目（含重复 key）累加。
                let sum = stack.len();
                stack.extend(
                    children
                        .iter()
                        .filter(|k| !cache.contains_key(*k))
                        .copied()
                        .map(Visit::Read),
                );
                stack.insert(sum, Visit::Sum(key, kind, children));
            }
            Visit::Sum(key, kind, children) => {
                let directory = matches!(kind, DIR | DIR_INDEX);
                let mut entry = SizeEntry {
                    kind,
                    files: u64::from(!directory),
                    bytes: 0,
                };
                for child in children {
                    let sub = cache.get(&child).context("missing child size")?;
                    ensure!(tree::legal_edge(kind, sub.kind), "invalid summary edge");
                    entry.bytes = entry
                        .bytes
                        .checked_add(sub.bytes)
                        .context("snapshot size overflow")?;
                    if directory {
                        entry.files = entry
                            .files
                            .checked_add(sub.files)
                            .context("file count overflow")?;
                    }
                }
                visiting.remove(&key);
                cache.insert(key, entry);
            }
        }
    }
    Ok(cache[&key])
}
fn snapshot_row(
    db: &Connection,
    info: store::SnapshotInfo,
    sizes: bool,
    cache: &mut SizeCache,
) -> Result<String> {
    let mut row = info.record();
    if sizes {
        let entry = size_entry(db, info.root, cache)?;
        ensure!(
            matches!(entry.kind, DIR | DIR_INDEX),
            "invalid snapshot root"
        );
        row.push_str(&format!("\t{}\t{}", entry.files, entry.bytes));
    }
    Ok(row)
}
pub fn snapshot_details(db: &Connection, info: store::SnapshotInfo) -> Result<String> {
    snapshot_row(db, info, true, &mut SizeCache::default())
}
/// 一次只返回十条。总数与结果来自同一个读事务；保留 ID 游标接口供流式遍历。
pub fn timeline(db: &mut Connection, page: i64, all: bool, sizes: bool) -> Result<String> {
    let offset = page
        .checked_sub(1)
        .filter(|n| *n >= 0)
        .and_then(|n| n.checked_mul(10))
        .context("invalid snapshot page")?;
    let filter = if all {
        ""
    } else {
        " WHERE kind <> 'rollback-protection'"
    };
    let tx = db.transaction()?;
    let total: i64 = tx.query_one(
        &format!("SELECT count(*) FROM snapshots{filter}"),
        [],
        |r| r.get(0),
    )?;
    let mut result = total.to_string();
    let mut cache = SizeCache::default();
    if offset < total {
        let mut st = tx.prepare(&format!("SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots{filter} ORDER BY created DESC,id DESC LIMIT 10 OFFSET ?"))?;
        let mut rows = st.query([offset])?;
        while let Some(r) = rows.next()? {
            result.push('\n');
            result.push_str(&snapshot_row(
                &tx,
                store::checked_snapshot(r)?,
                sizes,
                &mut cache,
            )?);
        }
    }
    tx.commit()?;
    Ok(result)
}
pub fn delete(db: &mut Connection, lo: i64, hi: i64) -> Result<usize> {
    delete_request(db, lo, hi, None)
}
pub fn delete_request(
    db: &mut Connection,
    lo: i64,
    hi: i64,
    request: Option<&str>,
) -> Result<usize> {
    ensure!(lo > 0 && hi >= lo, "invalid inclusive range");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    audit_references(&tx)?;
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
            let tag = tx
                .prepare_cached("SELECT codec FROM frames WHERE id=?")?
                .query_row([id], |r| r.get(0))?;
            if crate::codec::Frame::delta_tag(tag) {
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
    if let Some(req) = request {
        store::receipt(&tx, req, &count.to_string())?;
    }
    crate::volume::finish_delete(tx)?;
    Ok(count)
}
pub fn verify(db: &mut Connection) -> Result<(u64, u64)> {
    verify_with_resources(db, crate::resources::WorkerBudget::new(None, None)?)
}
pub fn verify_with_resources(
    db: &mut Connection,
    resources: crate::resources::WorkerBudget,
) -> Result<(u64, u64)> {
    verify_reporting(db, resources, None)
}

pub fn verify_reporting(
    db: &mut Connection,
    resources: crate::resources::WorkerBudget,
    report: Option<&dyn Fn(&str)>,
) -> Result<(u64, u64)> {
    let tx = db.transaction()?;
    let result = audit_inner(&tx, Some(resources), report)?;
    tx.commit()?;
    Ok(result)
}

fn edge(db: &Connection, id: i64, kind: u8, child: Key) -> Result<(i64, u8)> {
    let (cid, ck): (i64, u8) = db
        .prepare_cached("SELECT id,kind FROM objects WHERE key=?")?
        .query_row([child], |r| Ok((r.get(0)?, r.get(1)?)))?;
    ensure!(
        cid < id
            && if kind == DATA {
                ck == DATA
            } else {
                tree::legal_edge(kind, ck)
            },
        "invalid object graph"
    );
    Ok((cid, ck))
}

/// Group region chains for cache locality. Untrusted prefixes may influence order only:
/// callers LEFT JOIN this plan, so even an unknown or corrupt frame is still verified.
fn plan_region_reads(db: &Connection, reachable_only: bool) -> Result<()> {
    db.execute_batch("CREATE TEMP TABLE verify_family(id INTEGER PRIMARY KEY, head INTEGER NOT NULL, needed INTEGER NOT NULL)")?;
    let scope = if reachable_only {
        "verify_data"
    } else {
        "objects"
    };
    let mut links = db.prepare(&format!(
        "SELECT s.id,p.id FROM {scope} s CROSS JOIN frames f ON f.id=s.id
         JOIN objects p ON p.key=f.base AND p.id<s.id
         WHERE f.codec IN (11,12) ORDER BY s.id"
    ))?;
    let mut mark_parent = db.prepare(
        "INSERT INTO verify_family VALUES(?1,?1,1) ON CONFLICT(id) DO UPDATE SET needed=1",
    )?;
    let mut group_child =
        db.prepare("INSERT INTO verify_family SELECT ?1,head,0 FROM verify_family WHERE id=?2")?;
    let mut rows = links.query([])?;
    while let Some(r) = rows.next()? {
        let (child, parent): (i64, i64) = (r.get(0)?, r.get(1)?);
        // Parents precede children on disk; their first independent ancestor is already known.
        mark_parent.execute([parent])?;
        group_child.execute([child, parent])?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn read_plan_groups_interleaved_chains_without_expanding_scope() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE objects(id INTEGER PRIMARY KEY,key BLOB UNIQUE); CREATE TABLE frames(id INTEGER PRIMARY KEY,codec INTEGER,base BLOB); CREATE TABLE verify_data(id INTEGER PRIMARY KEY); INSERT INTO verify_data VALUES(1),(3),(5)")?;
    for (id, parent) in [(1u8, 0), (2, 0), (3, 1), (4, 2), (5, 3), (6, 4), (7, 99)] {
        db.execute("INSERT INTO objects VALUES(?,?)", params![id, [id; 32]])?;
        db.execute(
            "INSERT INTO frames VALUES(?,?,?)",
            params![id, if parent == 0 { 9 } else { 11 }, [parent as u8; 32]],
        )?;
    }
    for (reachable, expected) in [(false, vec![1, 3, 5, 2, 4, 6, 7]), (true, vec![1, 3, 5])] {
        plan_region_reads(&db, reachable)?;
        let scope = if reachable { "verify_data" } else { "objects" };
        let mut stmt = db.prepare(&format!("SELECT s.id FROM {scope} s LEFT JOIN verify_family f USING(id) ORDER BY coalesce(f.head,s.id),s.id"))?;
        let order = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(order, expected);
        let planned: usize =
            db.query_one("SELECT count(*) FROM verify_family", [], |r| r.get(0))?;
        assert_eq!(planned, if reachable { 3 } else { 6 });
        db.execute_batch("DROP TABLE verify_family")?;
    }
    Ok(())
}

/// Pending keys live on disk. Descending insertion order means all parents are
/// visited before their children, including when a subtree has multiple owners.
pub fn strict_root(db: &Connection, root: Key, budget: usize, workers: usize) -> Result<u64> {
    let _timer = crate::metrics::time(&crate::metrics::STRICT_VERIFY_US);
    db.execute_batch("CREATE TEMP TABLE pending_verify(id INTEGER PRIMARY KEY); CREATE TEMP TABLE verify_data(id INTEGER PRIMARY KEY)")?;
    ensure!(
        db.execute(
            "INSERT INTO pending_verify SELECT id FROM objects WHERE key=? AND kind IN (3,4)",
            [root]
        )? == 1,
        "invalid snapshot root"
    );
    let mut decoder = store::AuditDecoder::new(budget);
    let mut count = 0;
    loop {
        let row: Option<(i64, Key, u8)> = db
            .prepare_cached(
                "SELECT id,key,kind FROM objects WHERE id=(SELECT max(id) FROM pending_verify)",
            )?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((id, key, kind)) = row else { break };
        db.prepare_cached("DELETE FROM pending_verify WHERE id=?")?
            .execute([id])?;
        if kind != DATA {
            let (_, raw, _) = decoder.load(db, key, false)?;
            tree::children(&raw, kind, |_, child| {
                let (cid, _) = edge(db, id, kind, child)?;
                db.prepare_cached("INSERT OR IGNORE INTO pending_verify VALUES(?)")?
                    .execute([cid])?;
                Ok(())
            })?;
        } else {
            db.prepare_cached("INSERT OR IGNORE INTO verify_data(id) VALUES(?)")?
                .execute([id])?;
            let parent: Option<Key> = db
                .prepare_cached(
                    "SELECT CASE WHEN codec IN (8,11,12) THEN base END FROM frames WHERE id=?",
                )?
                .query_row([id], |r| r.get(0))?;
            if let Some(k) = parent {
                let (cid, _) = edge(db, id, DATA, k)?;
                db.prepare_cached("INSERT OR IGNORE INTO pending_verify VALUES(?)")?
                    .execute([cid])?;
            }
        }
        count += 1;
    }
    plan_region_reads(db, true)?;
    {
        let mut stmt = db.prepare(
            "SELECT o.key,coalesce(f.needed,0),f.head IS NULL AND coalesce(v.codec BETWEEN 9 AND 14,0)
             FROM verify_data d JOIN objects o USING(id) LEFT JOIN frames v ON v.id=d.id
             LEFT JOIN verify_family f ON f.id=d.id ORDER BY coalesce(f.head,d.id),d.id",
        )?;
        let mut rows = stmt.query([])?;
        // 独立区域并行回放。差分族仍按祖先顺序使用同一个已校验缓存，避免反复重建基帧。
        store::region_queue::run(
            workers,
            |submit| {
                while let Some(r) = rows.next()? {
                    let key = r.get(0)?;
                    if workers > 1 && r.get::<_, bool>(2)? {
                        submit((), store::DecodeJob::read(db, key)?)?;
                    } else {
                        decoder.load(db, key, r.get(1)?)?;
                    }
                }
                Ok(())
            },
            |(), _| Ok(()),
        )?;
    }
    db.execute_batch(
        "DROP TABLE pending_verify; DROP TABLE verify_data; DROP TABLE verify_family",
    )?;
    Ok(count)
}

struct VerifyLane {
    db: Connection,
    decoder: store::AuditDecoder,
    batch: Vec<(i64, Key, bool)>,
}

impl VerifyLane {
    fn decode_batch(&mut self) -> Result<Vec<(i64, Key)>> {
        let mut edges = Vec::new();
        for (id, key, needed) in self.batch.drain(..) {
            let (kind, _, dep) = self
                .decoder
                .load(&self.db, key, needed)
                .with_context(|| format!("object {id}"))?;
            ensure!(kind == DATA, "invalid data object {id}");
            if let Some(parent) = dep {
                edges.push((id, parent));
            }
        }
        Ok(edges)
    }
}

fn count_delta(tx: &Connection, id: i64, base: Key) -> Result<()> {
    ensure!(tx.prepare_cached("UPDATE tally SET n=n+1 WHERE id=(SELECT id FROM objects WHERE key=? AND id<? AND kind=0)")?.execute(params![base,id])?==1,"invalid delta base");
    Ok(())
}

fn flush_verify(tx: &Connection, lanes: &mut [VerifyLane]) -> Result<()> {
    std::thread::scope(|scope| -> Result<()> {
        let jobs: Vec<_> = lanes
            .iter_mut()
            .filter(|lane| !lane.batch.is_empty())
            .map(|lane| scope.spawn(move || lane.decode_batch()))
            .collect();
        for job in jobs {
            for (id, base) in job
                .join()
                .map_err(|_| anyhow::anyhow!("verification worker stopped"))??
            {
                count_delta(tx, id, base)?;
            }
        }
        Ok(())
    })
}

fn verify_lanes(
    tx: &Connection,
    resources: crate::resources::WorkerBudget,
) -> Result<Vec<VerifyLane>> {
    let Some(path) = tx.path().filter(|p| !p.is_empty()) else {
        return Ok(Vec::new());
    };
    let n = match std::env::var("ANVIL_VERIFY_WORKERS") {
        Ok(value) => {
            let n: usize = value.parse().context("invalid ANVIL_VERIFY_WORKERS")?;
            ensure!(n > 0, "ANVIL_VERIFY_WORKERS must be positive");
            n.min(resources.verify_workers())
        }
        Err(_) => resources.verify_workers(),
    };
    let data: usize = tx.query_one("SELECT count(*) FROM objects WHERE kind=0", [], |r| {
        r.get(0)
    })?;
    let n = n.min(data);
    if n <= 1 {
        return Ok(Vec::new());
    }
    // The coordinator has already read from the main database inside its transaction.
    // DELETE journaling keeps its shared read lock until all worker reads have finished.
    ensure!(
        tx.query_one("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))? == "delete",
        "unsupported verify journal mode"
    );
    let mut workers = Vec::with_capacity(n);
    for _ in 0..n {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.execute_batch(
            "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cell_size_check=ON;
                          PRAGMA cache_size=-2048; PRAGMA mmap_size=0; BEGIN",
        )?;
        workers.push(VerifyLane {
            db,
            decoder: store::AuditDecoder::new(resources.verify_cache() / n),
            batch: Vec::new(),
        });
    }
    Ok(workers)
}

pub(crate) fn audit_references(tx: &Connection) -> Result<(u64, u64)> {
    audit_inner(tx, None, None)
}
fn audit_inner(
    tx: &Connection,
    resources: Option<crate::resources::WorkerBudget>,
    report: Option<&dyn Fn(&str)>,
) -> Result<(u64, u64)> {
    let payloads = resources.is_some();
    let cache_bytes = resources.map_or(0, |r| r.verify_cache());
    let progress = payloads && std::env::var_os("ANVIL_VERIFY_PROGRESS").is_some();
    if payloads {
        if let Some(send) = report {
            send("sqlite");
        }
        if progress {
            eprintln!("Verify: SQLite integrity and foreign keys");
        }
        let integrity: String = tx.query_one("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(integrity == "ok", "SQLite integrity: {integrity}");
        // foreign_key_check 返回子表、rowid（无 rowid 的表为空）、父表和约束编号。
        let mut foreign_keys = tx.prepare("PRAGMA foreign_key_check")?;
        if let Some(row) = foreign_keys.query([])?.next()? {
            let child: String = row.get(0)?;
            let rowid: Option<i64> = row.get(1)?;
            let parent: String = row.get(2)?;
            anyhow::bail!("broken foreign key: table={child} rowid={rowid:?} parent={parent}");
        }
    }
    if let Some(send) = report {
        send("plan");
    }
    tx.execute_batch("CREATE TEMP TABLE tally(id INTEGER PRIMARY KEY, n INTEGER NOT NULL, height INTEGER);INSERT INTO tally(id,n) SELECT id,0 FROM objects;")?;
    if payloads {
        plan_region_reads(tx, false)?;
    }
    let mut lanes = if let Some(r) = resources {
        verify_lanes(tx, r)?
    } else {
        Vec::new()
    };
    let total: u64 = if progress || report.is_some() {
        tx.query_one("SELECT count(*) FROM objects", [], |r| r.get(0))?
    } else {
        0
    };
    if let Some(send) = report {
        send(&format!("objects=0/{total}"));
    }
    let mut tick = std::time::Instant::now();
    if progress {
        eprintln!(
            "Verify: checking {total} objects, {} decoding worker(s)",
            lanes.len().max(1)
        );
    }
    let mut queued = 0;
    let batch_limit = (64 * lanes.len()).max(256);
    let mut last_group = None;
    let mut lane = 0;
    let mut decoder = store::AuditDecoder::new(if lanes.is_empty() { cache_bytes } else { 0 });
    let mut objects = 0;
    let mut versions = 0;
    {
        let query = if payloads {
            "SELECT o.id,o.key,o.kind,coalesce(f.needed,0),coalesce(f.head,o.id) FROM objects o
             LEFT JOIN verify_family f ON f.id=o.id ORDER BY coalesce(f.head,o.id),o.id"
        } else {
            "SELECT id,key,kind,0 FROM objects ORDER BY id"
        };
        let mut all = tx.prepare(query)?;
        let mut rows = all.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let key: Key = r.get(1)?;
            let declared: u8 = r.get(2)?;
            objects += 1;
            if (progress || report.is_some()) && tick.elapsed().as_secs() >= 5 {
                // 仍在并行批次里排队的对象不能算作已通过。
                let checked = objects - 1 - queued as u64;
                if progress {
                    eprintln!("Verify: {checked} of {total} objects checked");
                }
                if let Some(send) = report {
                    send(&format!("objects={checked}/{total}"));
                }
                tick = std::time::Instant::now();
            }
            if declared == DATA && !lanes.is_empty() {
                let group: i64 = r.get(4)?;
                if last_group != Some(group) {
                    lane = lanes
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, l)| l.batch.len())
                        .unwrap()
                        .0;
                    last_group = Some(group);
                }
                lanes[lane].batch.push((id, key, r.get(3)?));
                queued += 1;
                if queued >= batch_limit {
                    flush_verify(tx, &mut lanes)?;
                    queued = 0;
                }
                continue;
            }
            let (kind, bytes, dependency) = if !payloads && declared == DATA {
                let (k, _, f) = store::stored(tx, &key)?;
                (k, std::sync::Arc::new(Vec::new()), f.base()?)
            } else {
                decoder
                    .load(tx, key, r.get(3)?)
                    .with_context(|| format!("object {id}"))?
            };
            if kind == DATA {
                if let Some(base) = dependency {
                    count_delta(tx, id, base)?;
                }
            } else {
                // 清单页按 ID 升序访问，所有子清单都已计算过；共享目录只计算一次。
                let track_height = payloads && matches!(kind, DIR | DIR_INDEX);
                let mut height = 0usize;
                tree::children(&bytes, kind, |name, child| {
                    let (cid, ck) = edge(tx, id, kind, child)?;
                    tx.prepare_cached("UPDATE tally SET n=n+1 WHERE id=?")?
                        .execute([cid])?;
                    if track_height && matches!(ck, DIR | DIR_INDEX) {
                        let h: usize = tx
                            .prepare_cached("SELECT height FROM tally WHERE id=?")?
                            .query_row([cid], |r| r.get(0))?;
                        height = height.max(h + usize::from(name.is_some()));
                    }
                    Ok(())
                })?;
                if track_height {
                    tx.prepare_cached("UPDATE tally SET height=? WHERE id=?")?
                        .execute(params![height, id])?;
                }
            }
        }
        flush_verify(tx, &mut lanes)?;
    }
    if let Some(send) = report {
        send("snapshots");
    }
    snapshots(tx, 1, i64::MAX, |snapshot, _, root| {
        ensure!(tx.prepare_cached("UPDATE tally SET n=n+1 WHERE id=(SELECT id FROM objects WHERE key=? AND kind IN (?,?))")?.execute(params![root,DIR,DIR_INDEX])?==1,"invalid snapshot root");
        if payloads {
            let height = tx
                .prepare_cached("SELECT height FROM tally JOIN objects USING(id) WHERE key=?")?
                .query_row([root], |r| r.get(0))?;
            tree::check_dir_depth(height).with_context(|| {
                format!("snapshot {snapshot} is outside the restore depth limit")
            })?;
        }
        versions += 1;
        Ok(())
    })?;
    if let Some(send) = report {
        send("refs");
    }
    if let Some((id, stored, counted)) = tx
        .query_row(
            "SELECT id,refs,n FROM objects JOIN tally USING(id) WHERE refs<>n OR n=0 LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?
    {
        anyhow::bail!("reference count mismatch: object {id}, stored={stored}, counted={counted}");
    }
    tx.execute_batch("DROP TABLE tally")?;
    if payloads {
        tx.execute_batch("DROP TABLE verify_family")?;
        if crate::metrics::enabled() {
            for lane in &lanes {
                decoder.hits += lane.decoder.hits;
                decoder.missed_parents += lane.decoder.missed_parents;
                decoder.saved_layers += lane.decoder.saved_layers;
                decoder.saved_payload += lane.decoder.saved_payload;
                decoder.peak_used += lane.decoder.peak_used;
            }
            eprintln!(
                "verify_cache_hits={} misses={} avoided_layers={} avoided_payload_bytes={} cache_peak_bytes={}",
                decoder.hits,
                decoder.missed_parents,
                decoder.saved_layers,
                decoder.saved_payload,
                decoder.peak_used
            );
        }
    }
    Ok((versions, objects))
}
