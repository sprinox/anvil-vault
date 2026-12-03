use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::io::Write;
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub const DB: &str = "service-v2.db";

pub fn open(repo: &Path, create: bool) -> Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
    let fresh = create && !repo.join(DB).try_exists()?;
    if fresh {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let db = Connection::open_with_flags(repo.join(DB), flags)
        .context("open local service queue (start serve first)")?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;")?;
    if fresh {
        db.execute_batch("BEGIN IMMEDIATE;
        CREATE TABLE settings(k TEXT PRIMARY KEY,v TEXT NOT NULL) WITHOUT ROWID;
        INSERT INTO settings VALUES('instance',lower(hex(randomblob(16))));
        CREATE TABLE jobs(seq INTEGER PRIMARY KEY,req TEXT NOT NULL UNIQUE,op TEXT NOT NULL,dep TEXT REFERENCES jobs(req),state TEXT NOT NULL,result TEXT NOT NULL DEFAULT '');
        CREATE INDEX waiting ON jobs(seq) WHERE state='queued';
        CREATE TABLE world_jobs(req TEXT PRIMARY KEY REFERENCES jobs(req), released INTEGER NOT NULL DEFAULT 0 CHECK(released IN (0,1))) WITHOUT ROWID; CREATE UNIQUE INDEX one_world_request ON world_jobs(released) WHERE released=0;
        CREATE TABLE job_warnings(req TEXT PRIMARY KEY REFERENCES jobs(req), warning TEXT NOT NULL) WITHOUT ROWID; COMMIT;")?;
    } else {
        // 已存在的队列必须具备完整结构，不能给旧队列补表、换实例号或清空未决任务。
        db.prepare("SELECT s.k,s.v,j.seq,j.req,j.op,j.dep,j.state,j.result,w.released,h.warning FROM settings s,jobs j,world_jobs w,job_warnings h WHERE w.req=h.req LIMIT 0")
            .context("unsupported or damaged service queue schema")?;
        db.query_one("SELECT v FROM settings WHERE k='instance'", [], |r| {
            r.get::<_, String>(0)
        })
        .context("service queue has no instance")?;
    }
    Ok(db)
}
pub fn valid_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id != "-"
            && id.len() <= 64
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "request id must be 1..64 ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}
pub fn number(s: &str) -> Result<i64> {
    let n = s.parse::<i64>()?;
    ensure!(n > 0, "expected positive snapshot id");
    Ok(n)
}
pub fn snapshot_metadata(kind: &str, note_hex: &str) -> Result<crate::store::SnapshotMetadata> {
    use crate::store::SnapshotKind;
    let kind = SnapshotKind::trigger(kind)?;
    let note_hex = if note_hex == "-" { "" } else { note_hex };
    ensure!(
        note_hex.len() <= 8192
            && note_hex.len().is_multiple_of(2)
            && note_hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid snapshot note encoding"
    );
    let mut bytes = Vec::with_capacity(note_hex.len() / 2);
    for pair in note_hex.as_bytes().as_chunks::<2>().0 {
        let pair = std::str::from_utf8(pair)?;
        bytes.push(u8::from_str_radix(pair, 16)?);
    }
    crate::store::SnapshotMetadata::new(
        kind,
        String::from_utf8(bytes).context("snapshot note is not UTF-8")?,
    )
}

fn operation(args: &[&str]) -> Result<String> {
    let s = match args {
        [
            op @ ("backup" | "backup-strict" | "backup-full" | "backup-full-strict" | "backup-live"
            | "backup-live-strict" | "verify" | "verify-detail" | "scrub" | "compact"
            | "repair-mirror" | "rebuild-index" | "space" | "watch" | "stop"),
        ] => op.to_string(),
        [
            op @ ("backup" | "backup-strict" | "backup-full" | "backup-full-strict" | "backup-live"
            | "backup-live-strict"),
            kind,
            note_hex,
        ] => {
            let metadata = snapshot_metadata(kind, note_hex)?;
            if metadata == crate::store::SnapshotMetadata::manual() {
                op.to_string()
            } else {
                let encoded = if metadata.note.is_empty() {
                    "-".into()
                } else {
                    crate::hex_encode(metadata.note.as_bytes())
                };
                format!("{op} {} {encoded}", metadata.kind.as_str())
            }
        }
        [
            op @ ("restore" | "restore-durable" | "rollback" | "delete"),
            n,
        ] => format!("{op} {}", number(n)?),
        ["delete-range", l, h] => {
            let (l, h) = (number(l)?, number(h)?);
            ensure!(h >= l, "reversed range");
            format!("delete-range {l} {h}")
        }
        ["list"] => "list 0".into(),
        ["list", v] => {
            let n = v.parse::<i64>()?;
            ensure!(n >= 0, "negative cursor");
            format!("list {n}")
        }
        _ => bail!("unknown operation or arguments (see docs/SERVICE.md)"),
    };
    Ok(s)
}
pub fn escape(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\t', "%09")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}
fn line(db: &Connection, id: &str) -> Result<(String, String)> {
    db.query_row("SELECT state,result FROM jobs WHERE req=?", [id], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .optional()?
    .context("unknown request id")
}
fn emit(out: &mut dyn Write, id: &str, state: &str, result: &str) -> Result<()> {
    writeln!(out, "AV1\t{id}\t{state}\t{}", escape(result))?;
    Ok(())
}
pub struct WorldReady<'a> {
    pub instance: &'a str,
    pub phase: &'a str,
    pub allow_rollback: bool,
}

pub fn enqueue(
    db: &mut Connection,
    id: &str,
    args: &[&str],
    ready: Option<WorldReady<'_>>,
) -> Result<(String, String, String)> {
    valid_id(id)?;
    let (args, dep) = if let [args @ .., "--after", d] = args {
        valid_id(d)?;
        (args, Some(*d))
    } else {
        (args, None)
    };
    let op = operation(args)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let required = if op.starts_with("backup") {
        Some("saved")
    } else if op.starts_with("rollback ") {
        Some("stopped")
    } else {
        None
    };
    ensure!(
        ready.as_ref().map(|w| w.phase) == required,
        "world operations require world-submit with the matching Java preparation"
    );
    if let Some(w) = &ready {
        super::peer::instance(&tx, w.instance)?;
    }
    let old: Option<(String, Option<String>)> = tx
        .query_row("SELECT op,dep FROM jobs WHERE req=?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if let Some((o, d)) = old {
        ensure!(
            o == op && d.as_deref() == dep,
            "request id already bound to a different operation"
        );
    } else {
        // 已有请求仍可用原 ID 重取回执；禁用策略只阻止新回滚进入队列。
        if required == Some("stopped") {
            ensure!(
                ready.as_ref().is_some_and(|w| w.allow_rollback),
                super::ROLLBACK_DISABLED
            );
        }
        ensure!(
            tx.query_one("SELECT v='1' FROM settings WHERE k='accepting'", [], |r| {
                r.get::<_, bool>(0)
            })?,
            "service is draining or stopped"
        );
        // 给排空队列的 stop 留一个位置。它入队后便关闭入口。
        ensure!(
            op == "stop"
                || tx.query_one(
                    "SELECT count(*)<4096 FROM jobs WHERE state='queued'",
                    [],
                    |r| r.get::<_, bool>(0)
                )?,
            "queue full"
        );
        if let Some(d) = dep {
            line(&tx, d)?;
        }
        ensure!(
            op != "stop" || dep.is_none(),
            "stop cannot depend on another job"
        );
        tx.execute(
            "INSERT INTO jobs(req,op,dep,state) VALUES(?,?,?,'queued')",
            params![id, op, dep],
        )?;
        if ready.is_some() {
            tx.execute("INSERT INTO world_jobs(req) VALUES(?)", [id])
                .context("another world request is awaiting completion or release")?;
        }
        if op == "stop" {
            tx.execute("UPDATE settings SET v='0' WHERE k='accepting'", [])?;
        }
    }
    let (s, r) = line(&tx, id)?;
    tx.commit()?;
    Ok((op, s, r))
}
pub fn control(
    out: &mut dyn Write,
    db: &mut Connection,
    args: &[&str],
    changes: &super::Changes,
) -> Result<()> {
    match args {
        ["stop"] => {
            let id: String =
                db.query_row("SELECT 'stop-' || lower(hex(randomblob(16)))", [], |r| {
                    r.get(0)
                })?;
            match enqueue(db, &id, &["stop"], None) {
                Ok((_, state, result)) => {
                    changes.notify();
                    emit(out, &id, &state, &result)
                }
                Err(err) => {
                    // 重复 stop 时返回正在排空队列的同一请求号。
                    let active: Option<String> = db.query_row("SELECT req FROM jobs WHERE op='stop' AND (SELECT v FROM settings WHERE k='accepting')='0' ORDER BY seq DESC LIMIT 1", [], |r| r.get(0)).optional()?;
                    let id = active.ok_or(err)?;
                    let (state, result) = line(db, &id)?;
                    emit(out, &id, &state, &result)
                }
            }
        }
        ["submit", id, rest @ ..] => {
            let (_, state, result) = enqueue(db, id, rest, None)?;
            changes.notify();
            emit(out, id, &state, &result)
        }
        ["status", id] => {
            let (s, r) = line(db, id)?;
            emit(out, id, &s, &r)?;
            Ok(())
        }
        ["wait", id] | ["wait", id, _] => {
            let ms = args
                .get(2)
                .map(|v| v.parse::<u64>())
                .transpose()?
                .unwrap_or(30000);
            ensure!(ms <= 30000, "maximum wait is 30000 ms");
            let start = Instant::now();
            loop {
                let seen = changes.generation();
                let (s, r) = line(db, id)?;
                if !matches!(s.as_str(), "queued" | "waiting" | "running")
                    || start.elapsed() >= Duration::from_millis(ms)
                {
                    emit(out, id, &s, &r)?;
                    return Ok(());
                }
                changes.wait(
                    seen,
                    Duration::from_millis(ms).saturating_sub(start.elapsed()),
                );
            }
        }
        ["cancel", id] => {
            let changed = db.execute(
                "UPDATE jobs SET state='cancelled' WHERE req=? AND state IN ('queued','waiting') AND op<>'stop'",
                [id],
            )?;
            ensure!(
                changed == 1,
                "only queued or waiting non-stop jobs can be cancelled"
            );
            changes.notify();
            emit(out, id, "cancelled", "")?;
            Ok(())
        }
        ["jobs"] => {
            let mut st = db.prepare("SELECT req,state,op FROM jobs ORDER BY seq DESC LIMIT 128")?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                emit(
                    out,
                    r.get_ref(0)?.as_str()?,
                    r.get_ref(1)?.as_str()?,
                    r.get_ref(2)?.as_str()?,
                )?;
            }
            Ok(())
        }
        _ => bail!(
            "invalid ctl command; see docs/SERVICE.md for job, recovery and Java peer commands"
        ),
    }
}
pub fn claim(db: &mut Connection, changes: &super::Changes) -> Result<Option<(String, String)>> {
    let first = "SELECT req FROM jobs WHERE state='queued' ORDER BY seq LIMIT 1";
    if !db.prepare_cached(first)?.exists([])? {
        return Ok(None);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = tx.query_row("SELECT j.req,j.op,p.state FROM jobs j LEFT JOIN jobs p ON j.dep=p.req WHERE j.state='queued' ORDER BY j.seq LIMIT 1", [], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?))).optional()?;
    let Some((id, op, dep)) = job else {
        return Ok(None);
    };
    if dep.is_some_and(|state| state != "done") {
        finish(&tx, &id, "skipped", "prerequisite did not succeed")?;
        tx.commit()?;
        changes.notify();
        return Ok(None);
    }
    if op.starts_with("backup") || op.starts_with("rollback ") {
        ensure!(
            tx.prepare("SELECT 1 FROM world_jobs WHERE req=? AND released=0")?
                .exists([&id])?,
            "world job missing preparation"
        );
    }
    finish(&tx, &id, "running", "")?;
    tx.commit()?;
    Ok(Some((id, op)))
}
pub fn finish(db: &Connection, id: &str, state: &str, result: &str) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE jobs SET state=?,result=? WHERE req=?",
            [state, result, id]
        )? == 1,
        "missing job"
    );
    Ok(())
}
