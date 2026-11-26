mod backup;
mod codec;
mod daemon;
mod maintenance;
mod metrics;
mod region;
mod restore;
mod store;
mod tracking;
mod tree;
use anyhow::{Context, Result, bail};
use std::{env, fs, path::Path};
const USAGE: &str = "anvil-vault init REPO\nanvil-vault backup REPO SOURCE [--strict]\nanvil-vault list REPO\nanvil-vault restore REPO ID NEW_FOLDER [--durable]\nanvil-vault delete REPO ID\nanvil-vault delete-range REPO FIRST LAST\nanvil-vault verify REPO\nanvil-vault compact REPO";
fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        println!(
            "{USAGE}\nanvil-vault start|serve REPO WORLD [--allow-rollback]\nanvil-vault ctl REPO submit ID OP [ARGS] [--after ID] | status ID | wait ID [MS] | cancel ID | jobs | health | resolve-rollback ID\nanvil-vault ctl REPO world-info | world-submit INSTANCE ID saved BACKUP_MODE | world-submit INSTANCE ID stopped rollback SNAPSHOT | world-wait INSTANCE ID MS | world-release INSTANCE ID"
        );
        return Ok(());
    }
    let cmd = args[0].to_str().context("invalid command")?;
    let repo = Path::new(args.get(1).context(USAGE)?);
    if matches!(cmd, "start" | "serve" | "ctl") {
        return daemon::command(cmd, repo, &args[2..]);
    }
    if cmd == "init" && args.len() == 2 {
        return store::init(repo);
    }
    let started = std::time::Instant::now();
    let _lock = {
        let _t = metrics::time(&metrics::LOCK_US);
        store::job_lock(
            repo,
            matches!(cmd, "backup" | "delete" | "delete-range" | "compact"),
        )?
    };
    let mut db = store::open(repo)?;
    let number = |i: usize| -> Result<i64> { Ok(args[i].to_str().context("invalid id")?.parse()?) };
    match (cmd, args.len()) {
        ("backup", 3 | 4) if args.len() == 3 || args[3] == "--strict" => {
            let mut cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            cfg.strict = args.len() == 4;
            let id = backup::run(&mut db, repo, Path::new(&args[2]), cfg)?;
            println!("{id}");
            if cfg.strict {
                eprintln!("verified reachable content and committed snapshot {id}");
            } else {
                eprintln!("committed snapshot {id} (reused content not reverified)");
            }
        }
        ("list", 2) => maintenance::snapshots(&db, 1, i64::MAX, |id, ts, _| {
            println!("{id}\t{ts}");
            Ok(())
        })?,
        ("restore", 4) => restore::run(&mut db, repo, number(2)?, Path::new(&args[3]))?,
        ("restore", 5) if args[4] == "--durable" => {
            restore::restore(&mut db, repo, number(2)?, Path::new(&args[3]), true)?
        }
        ("delete", 3) | ("delete-range", 4) => {
            let lo = number(2)?;
            let hi = if args.len() == 4 { number(3)? } else { lo };
            println!("deleted {}", maintenance::delete(&mut db, lo, hi)?);
        }
        ("verify", 2) => {
            let (s, o) = maintenance::verify(&mut db)?;
            println!("verified {s} snapshots, {o} objects");
        }
        ("compact", 2) => db.execute_batch("VACUUM")?,
        _ => bail!(USAGE),
    }
    if metrics::enabled() {
        eprint!("wall_ms={}", started.elapsed().as_millis());
        metrics::report();
    }
    Ok(())
}

#[cfg(test)]
mod tests;
