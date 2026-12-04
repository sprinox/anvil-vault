//! Java prepares the world; only a matching durable completion permits its next action.
use super::{queue, setting};
use crate::{maintenance, store};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::io::Write;
use std::time::{Duration, Instant};

pub(super) fn instance(q: &Connection, expected: &str) -> Result<()> {
    ensure!(
        setting(q, "instance")? == expected,
        "wrong repository instance"
    );
    Ok(())
}
pub fn fence(q: &Connection) -> Result<Option<String>> {
    Ok(
        q.query_row("SELECT v FROM settings WHERE k='rollback'", [], |r| {
            r.get(0)
        })
        .optional()?,
    )
}
pub fn intent(q: &Connection, id: &str) -> Result<()> {
    q.execute("INSERT INTO settings VALUES('rollback',?)", [id])?;
    Ok(())
}
pub fn clear(q: &Connection, id: &str) -> Result<()> {
    ensure!(
        q.execute("DELETE FROM settings WHERE k='rollback' AND v=?", [id])? == 1,
        "rollback intent mismatch"
    );
    Ok(())
}
fn emit(
    out: &mut dyn Write,
    inst: &str,
    id: &str,
    op: &str,
    state: &str,
    result: &str,
) -> Result<()> {
    writeln!(
        out,
        "AVP2\t{inst}\t{id}\t{op}\t{state}\t{}",
        queue::escape(result)
    )?;
    Ok(())
}
fn report_job(
    out: &mut dyn Write,
    q: &Connection,
    inst: &str,
    id: &str,
    ms: u64,
    world: bool,
    changes: &super::Changes,
) -> Result<()> {
    instance(q, inst)?;
    queue::valid_id(id)?;
    ensure!(ms <= 30000, "maximum wait is 30000 ms");
    let since = Instant::now();
    let mut query = q.prepare(if world {
        "SELECT op,CASE WHEN released=1 THEN 'released' ELSE state END,result FROM jobs JOIN world_jobs USING(req) WHERE req=?"
    } else {
        "SELECT op,state,result FROM jobs WHERE req=? AND NOT EXISTS(SELECT 1 FROM world_jobs WHERE req=jobs.req)"
    })?;
    loop {
        let seen = changes.generation();
        let (op, state, result) = query
            .query_row([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .optional()?
            .context("unknown request")?;
        if !matches!(state.as_str(), "queued" | "waiting" | "running")
            || since.elapsed() >= Duration::from_millis(ms)
        {
            emit(out, inst, id, &op, &state, &result)?;
            return Ok(());
        }
        changes.wait(
            seen,
            Duration::from_millis(ms).saturating_sub(since.elapsed()),
        );
    }
}
pub fn control(
    out: &mut dyn Write,
    q: &mut Connection,
    repo: &std::path::Path,
    args: &[&str],
    allow_rollback: bool,
    changes: &super::Changes,
) -> Result<()> {
    match args {
        ["world-roots", inst] => {
            instance(q, inst)?;
            let mut roots = vec![std::path::PathBuf::from(setting(q, "world")?)];
            roots.extend(super::worlds::bound_extras(q)?);
            emit(
                out,
                inst,
                "-",
                "roots",
                "info",
                &serde_json::to_string(&roots)?,
            )
        }
        ["world-info"] | ["world-info", _, "rollback"] => {
            let op = if let [_, inst, "rollback"] = args {
                instance(q, inst)?;
                ensure!(allow_rollback, super::ROLLBACK_DISABLED);
                ensure!(
                    setting(q, "accepting")? == "1",
                    "service is draining or stopped"
                );
                "rollback-check"
            } else {
                "info"
            };
            let active: Option<String> = q
                .query_row("SELECT req FROM world_jobs WHERE released=0", [], |r| {
                    r.get(0)
                })
                .optional()?;
            emit(
                out,
                &setting(q, "instance")?,
                "-",
                op,
                "info",
                active.as_deref().unwrap_or("-"),
            )?;
            Ok(())
        }
        ["world-submit", inst, id, phase, op @ ..] => {
            let ready = queue::WorldReady {
                instance: inst,
                phase,
                allow_rollback,
            };
            queue::enqueue(q, id, op, Some(ready))?;
            changes.notify();
            report_job(out, q, inst, id, 0, true, changes)
        }
        ["world-wait", inst, id, ms] => report_job(out, q, inst, id, ms.parse()?, true, changes),
        ["world-admin-submit", inst, id, op @ ..] => {
            instance(q, inst)?;
            let (op, state, result) = queue::enqueue(q, id, op, None)?;
            changes.notify();
            emit(out, inst, id, &op, &state, &result)?;
            Ok(())
        }
        ["world-admin-wait", inst, id, ms] => {
            report_job(out, q, inst, id, ms.parse()?, false, changes)
        }
        ["world-backup-report", inst, id] => {
            instance(q, inst)?;
            queue::valid_id(id)?;
            let report: Option<String> = q.query_row("SELECT v FROM settings WHERE k='last_backup_report' AND EXISTS(SELECT 1 FROM jobs WHERE req=? AND state='done')", [id], |r|r.get(0)).optional()?;
            let value = report
                .as_deref()
                .and_then(|s| s.split_once(' '))
                .filter(|(req, _)| *req == *id)
                .map_or("-", |(_, s)| s);
            emit(out, inst, id, "backup-report", "info", value)
        }
        ["world-warning", inst, id] => {
            instance(q, inst)?;
            queue::valid_id(id)?;
            let warning: String = q.query_row("SELECT CASE WHEN state='done' THEN coalesce(warning,'') ELSE '' END FROM jobs LEFT JOIN job_warnings USING(req) WHERE req=?", [id], |r| r.get(0))?;
            emit(out, inst, id, "warning", "info", &warning)
        }
        ["world-snapshot", inst, id] | ["world-snapshot", inst, id, "sizes"] => {
            instance(q, inst)?;
            let id_num = queue::number(id)?;
            let _lock = store::job_lock(repo, false)?;
            let db = store::open(repo)?;
            let info = store::snapshot_info(&db, id_num)?;
            let row = if args.len() == 4 {
                maintenance::snapshot_details(&db, info)?
            } else {
                info.record()
            };
            emit(out, inst, id, "snapshot", "done", &row)?;
            Ok(())
        }
        ["world-page", inst, page, filter @ ("all" | "normal")]
        | [
            "world-page",
            inst,
            page,
            filter @ ("all" | "normal"),
            "sizes",
        ] => {
            instance(q, inst)?;
            let n = queue::number(page)?;
            let _lock = store::job_lock(repo, false)?;
            let result = maintenance::timeline(
                &mut store::open(repo)?,
                n,
                *filter == "all",
                args.len() == 5,
            )?;
            emit(out, inst, page, "page", "done", &result)
        }
        ["world-list", inst, cursor, limit] => {
            instance(q, inst)?;
            let after = cursor.parse::<i64>()?;
            let limit = limit.parse::<usize>()?;
            ensure!(
                after >= 0 && (1..=256).contains(&limit),
                "invalid snapshot page"
            );
            let _lock = store::job_lock(repo, false)?;
            let db = store::open(repo)?;
            let mut records = Vec::new();
            let mut last_id = None;
            let more = maintenance::page(&db, after, limit, |snapshot| {
                last_id = Some(snapshot.id);
                records.push(snapshot.record());
                Ok(())
            })?;
            let mut result = if more {
                last_id.context("empty non-final page")?.to_string()
            } else {
                "-".into()
            };
            for record in records {
                result.push('\n');
                result.push_str(&record);
            }
            emit(out, inst, cursor, "list", "done", &result)?;
            Ok(())
        }
        ["world-release", inst, id] => {
            instance(q, inst)?;
            queue::valid_id(id)?;
            let tx = q.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure!(fence(&tx)?.is_none(), "unresolved rollback");
            ensure!(tx.execute("UPDATE world_jobs SET released=1 WHERE req=? AND EXISTS(SELECT 1 FROM jobs WHERE req=world_jobs.req AND state IN ('done','failed','cancelled','skipped','uncertain'))", [id])? == 1, "unknown or unfinished world request");
            tx.commit()?;
            changes.notify();
            report_job(out, q, inst, id, 0, true, changes)
        }
        _ => bail!("invalid world command; see docs/SERVICE.md"),
    }
}
