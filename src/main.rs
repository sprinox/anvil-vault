mod backup;
mod codec;
mod daemon;
mod maintenance;
mod metrics;
mod prime_import;
mod region;
mod resources;
mod restore;
mod store;
mod tracking;
mod tree;
mod volume;
use anyhow::{Context, Result, bail};
use std::{env, fs, path::Path};
const USAGE: &str = "anvil-vault init REPO\nanvil-vault backup REPO SOURCE [--memory-mib N] [--strict] [--type manual|automatic] [--note TEXT]\nanvil-vault list REPO\nanvil-vault snapshot-info REPO ID\nanvil-vault restore REPO ID NEW_FOLDER [--durable]\nanvil-vault delete REPO ID\nanvil-vault delete-range REPO FIRST LAST\nanvil-vault verify REPO [--memory-mib N]\nanvil-vault space REPO\nanvil-vault compact REPO\nanvil-vault rebuild-index REPO\nanvil-vault repair-mirror REPO\nanvil-vault prime-import-status REPO SOURCE_ROOT FINGERPRINT PRIME_ID CREATED_SECONDS\nanvil-vault prime-import-db REPO SOURCE_ROOT FINGERPRINT [--memory-mib N] [--mca-cache-mib N]";

fn key_arg(args: &[std::ffi::OsString], index: usize) -> Result<store::Key> {
    let value = args[index].to_str().context("invalid key")?;
    if value.len() != 64 {
        bail!("fingerprint must be 64 hexadecimal characters");
    }
    let mut key = [0; 32];
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        bail!("fingerprint must contain complete hexadecimal bytes");
    }
    for (byte, pair) in key.iter_mut().zip(pairs) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    Ok(key)
}
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}
fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        println!(
            "{USAGE}\nanvil-vault start|serve REPO WORLD [--allow-rollback]\nanvil-vault ctl REPO submit ID OP [ARGS] [--after ID] | status ID | wait ID [MS] | cancel ID | jobs | health | resolve-rollback ID\nanvil-vault ctl REPO world-info | world-submit INSTANCE ID saved BACKUP_MODE [automatic|manual NOTE_HEX] | world-submit INSTANCE ID stopped rollback SNAPSHOT | world-wait INSTANCE ID MS | world-release INSTANCE ID | world-list INSTANCE CURSOR LIMIT | world-snapshot INSTANCE ID | world-admin-submit INSTANCE ID OP [ARGS] | world-admin-wait INSTANCE ID MS | world-warning INSTANCE ID"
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
    store::check_index_header(repo)?;
    let started = std::time::Instant::now();
    let _lock = {
        let _t = metrics::time(&metrics::LOCK_US);
        store::job_lock(
            repo,
            matches!(
                cmd,
                "backup"
                    | "delete"
                    | "delete-range"
                    | "compact"
                    | "repair-mirror"
                    | "prime-import"
                    | "prime-import-db"
                    | "rebuild-index"
                    | "prime-import-status"
            ),
        )?
    };
    if cmd == "rebuild-index" && args.len() == 2 {
        return volume::rebuild(repo);
    }
    let mut db = store::open(repo)?;
    let number = |i: usize| -> Result<i64> { Ok(args[i].to_str().context("invalid id")?.parse()?) };
    match (cmd, args.len()) {
        ("prime-import-status", 6) => {
            let source = Path::new(&args[2])
                .canonicalize()?
                .to_string_lossy()
                .into_owned();
            match store::prime_import_status(
                &db,
                &source,
                &key_arg(&args, 3)?,
                number(4)?,
                number(5)?,
            )? {
                Some(id) => println!("{id}"),
                None => println!("missing"),
            }
        }
        ("prime-import", 7) => {
            let source = Path::new(&args[4])
                .canonicalize()?
                .to_string_lossy()
                .into_owned();
            let mut cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            cfg.strict = true;
            let id = backup::import_prime_backup(
                &mut db,
                repo,
                Path::new(&args[2]),
                cfg,
                backup::PrimeImport {
                    source: &source,
                    fingerprint: key_arg(&args, 5)?,
                    source_id: number(6)?,
                    source_created: number(3)?,
                },
            )?;
            println!("{id}");
            eprintln!(
                "verified and committed Prime Backup source version {} as snapshot {id}",
                number(6)?
            );
        }
        ("prime-import-db", 4 | 6 | 8) => {
            let mut memory = None;
            let mut cache = None;
            for [flag, value] in args[4..].as_chunks::<2>().0 {
                let dest = match flag.to_str() {
                    Some("--memory-mib") => &mut memory,
                    Some("--mca-cache-mib") => &mut cache,
                    _ => bail!(USAGE),
                };
                anyhow::ensure!(dest.is_none(), "duplicate resource option");
                *dest = Some(
                    value
                        .to_str()
                        .context("invalid MiB value")?
                        .parse::<usize>()?,
                );
            }
            let resources = resources::WorkerBudget::new(memory, cache)?;
            let source = Path::new(&args[2]).canonicalize()?;
            let source = if source.is_file() {
                source
                    .parent()
                    .context("database path has no parent")?
                    .to_path_buf()
            } else {
                source
            };
            let mut cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            cfg.strict = true;
            prime_import::run(
                &mut db,
                repo,
                &source,
                key_arg(&args, 3)?,
                cfg,
                resources,
                |event| {
                    println!("ANVIL_PRIME\t{}", serde_json::to_string(event)?);
                    use std::io::Write;
                    std::io::stdout().flush()?;
                    Ok(())
                },
            )?;
        }
        ("backup", 3..) => {
            let mut cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            cfg.strict = false;
            let mut kind = store::SnapshotKind::Manual;
            let mut note = "";
            let mut flags = args[3..].iter();
            while let Some(flag) = flags.next() {
                match flag.to_str() {
                    Some("--strict") => cfg.strict = true,
                    Some("--memory-mib") => {
                        cfg.memory_mib = Some(codec::Options::memory_limit(
                            flags
                                .next()
                                .and_then(|v| v.to_str())
                                .context("expected backup memory budget")?,
                        )?)
                    }
                    Some("--note") => {
                        note = flags
                            .next()
                            .and_then(|value| value.to_str())
                            .context("expected UTF-8 note")?
                    }
                    Some("--type") => {
                        kind = store::SnapshotKind::trigger(
                            flags
                                .next()
                                .and_then(|value| value.to_str())
                                .context("expected backup type")?,
                        )?
                    }
                    _ => bail!(USAGE),
                }
            }
            let id = backup::tracked(
                &mut db,
                repo,
                Path::new(&args[2]),
                cfg,
                backup::Tracking::default(),
                store::SnapshotMetadata::new(kind, note)?,
            )?;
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
        ("snapshot-info", 3) => {
            let snapshot = store::snapshot_info(&db, number(2)?)?;
            println!("{}", snapshot.record());
        }
        ("restore", 4) => restore::run(&mut db, repo, number(2)?, Path::new(&args[3]))?,
        ("restore", 5) if args[4] == "--durable" => {
            restore::restore(&mut db, repo, number(2)?, Path::new(&args[3]), true)?
        }
        ("delete", 3) | ("delete-range", 4) => {
            let lo = number(2)?;
            let hi = if args.len() == 4 { number(3)? } else { lo };
            println!("deleted {}", maintenance::delete(&mut db, lo, hi)?);
        }
        ("verify", 2 | 4) => {
            let memory = if args.len() == 4 {
                anyhow::ensure!(args[2] == "--memory-mib", USAGE);
                Some(usize::try_from(number(3)?)?)
            } else {
                None
            };
            let (s, o) = maintenance::verify_with_resources(
                &mut db,
                resources::WorkerBudget::new(memory, None)?,
            )?;
            println!("verified {s} snapshots, {o} objects");
        }
        ("compact", 2) => volume::compact(&mut db)?,
        ("repair-mirror", 2) => volume::repair_mirror(&db)?,
        ("space", 2) => println!("{}", volume::space(&db)?),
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
