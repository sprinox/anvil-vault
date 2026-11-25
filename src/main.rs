mod backup;
mod codec;
mod maintenance;
mod restore;
mod store;
mod tree;
use anyhow::{Context, Result, bail};
use std::{env, fs, path::Path};
const USAGE: &str = "anvil-vault init REPO\nanvil-vault backup REPO SOURCE\nanvil-vault list REPO\nanvil-vault restore REPO ID NEW_FOLDER\nanvil-vault delete REPO ID\nanvil-vault delete-range REPO FIRST LAST\nanvil-vault verify REPO\nanvil-vault compact REPO";
fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    let cmd = args[0].to_str().context("invalid command")?;
    let repo = Path::new(args.get(1).context(USAGE)?);
    if cmd == "init" && args.len() == 2 {
        return store::init(repo);
    }
    let mut db = store::open(repo)?;
    let number = |i: usize| -> Result<i64> { Ok(args[i].to_str().context("invalid id")?.parse()?) };
    match (cmd, args.len()) {
        ("backup", 3) => {
            let cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            println!("{}", backup::run(&mut db, repo, Path::new(&args[2]), cfg)?);
        }
        ("list", 2) => maintenance::snapshots(&db, 1, i64::MAX, |id, ts, _| {
            println!("{id}\t{ts}");
            Ok(())
        })?,
        ("restore", 4) => restore::run(&mut db, repo, number(2)?, Path::new(&args[3]))?,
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
    Ok(())
}

#[cfg(test)]
mod tests;
