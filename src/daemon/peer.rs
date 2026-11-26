//! Java prepares the world; only a matching durable completion permits its next action.
use super::{queue, setting};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::{
    thread,
    time::{Duration, Instant},
};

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
fn emit(inst: &str, id: &str, op: &str, state: &str, result: &str) {
    println!(
        "AVP2\t{inst}\t{id}\t{op}\t{state}\t{}",
        queue::escape(result)
    );
}
pub fn report(q: &Connection, inst: &str, id: &str, ms: u64) -> Result<()> {
    instance(q, inst)?;
    queue::valid_id(id)?;
    let since = Instant::now();
    let mut query = q.prepare("SELECT op,CASE WHEN released=1 THEN 'released' ELSE state END,result FROM jobs JOIN world_jobs USING(req) WHERE req=?")?;
    loop {
        let (op, state, result) = query
            .query_row([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .optional()?
            .context("unknown world request")?;
        if !matches!(state.as_str(), "queued" | "running")
            || since.elapsed() >= Duration::from_millis(ms)
        {
            emit(inst, id, &op, &state, &result);
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
}
pub fn control(q: &mut Connection, args: &[&str]) -> Result<()> {
    match args {
        ["world-info"] => {
            let active: Option<String> = q
                .query_row("SELECT req FROM world_jobs WHERE released=0", [], |r| {
                    r.get(0)
                })
                .optional()?;
            emit(
                &setting(q, "instance")?,
                "-",
                "info",
                "info",
                active.as_deref().unwrap_or("-"),
            );
            Ok(())
        }
        ["world-submit", inst, id, phase, op @ ..] => queue::submit(q, id, op, Some((inst, phase))),
        ["world-wait", inst, id, ms] => report(q, inst, id, ms.parse()?),
        ["world-release", inst, id] => {
            instance(q, inst)?;
            queue::valid_id(id)?;
            let tx = q.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure!(fence(&tx)?.is_none(), "unresolved rollback");
            ensure!(tx.execute("UPDATE world_jobs SET released=1 WHERE req=? AND EXISTS(SELECT 1 FROM jobs WHERE req=world_jobs.req AND state IN ('done','failed','cancelled','skipped','uncertain'))", [id])? == 1, "unknown or unfinished world request");
            tx.commit()?;
            report(q, inst, id, 0)
        }
        _ => bail!("invalid world command; see docs/SERVICE.md"),
    }
}
