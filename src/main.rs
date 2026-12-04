mod backup;
mod codec;
mod daemon;
mod maintenance;
mod metrics;
mod prime_import;
mod region;
mod repo_log;
mod resources;
mod restore;
mod store;
mod tracking;
mod tree;
mod volume;
use anyhow::{Context, Result, bail};
use std::{env, ffi::OsString, fs, path::Path};
const USAGE: &str = "REPO defaults to ./anvil-vault-repo (current working directory); use --repo PATH in place of [REPO] to select it explicitly.
anvil-vault init [REPO]
anvil-vault backup [REPO] SOURCE [--world PATH]... [--memory-mib N] [--strict] [--type manual|automatic] [--note TEXT]
anvil-vault list [REPO]
anvil-vault snapshot-info [REPO] ID
anvil-vault restore [REPO] ID NEW_FOLDER [--durable]
anvil-vault delete [REPO] ID
anvil-vault delete-range [REPO] FIRST LAST
anvil-vault verify [REPO] [--memory-mib N]
anvil-vault scrub [REPO]
anvil-vault space [REPO]
anvil-vault compact [REPO]
anvil-vault rebuild-index [REPO]
anvil-vault repair-mirror [REPO]
anvil-vault start|serve [REPO] WORLD [--world PATH]... [--no-rollback | --allow-rollback] (rollback enabled by default)
anvil-vault ctl [REPO] submit ID OP [ARGS] [--after ID] | status ID | wait ID [MS] | cancel ID | jobs | health | stop | ensure-running INSTANCE | resolve-rollback ID
anvil-vault ctl [REPO] world-info [INSTANCE rollback] | world-roots INSTANCE | world-submit INSTANCE ID saved BACKUP_MODE [automatic|manual NOTE_HEX] | world-submit INSTANCE ID stopped rollback SNAPSHOT | world-wait INSTANCE ID MS | world-release INSTANCE ID | world-list INSTANCE CURSOR LIMIT | world-page INSTANCE PAGE normal|all [sizes] | world-snapshot INSTANCE ID [sizes] | world-backup-report INSTANCE REQUEST | world-admin-submit INSTANCE ID OP [ARGS] | world-admin-wait INSTANCE ID MS | world-warning INSTANCE ID";

/// 只看选项之前的位置参数，不探测目录，也不把 --note 等选项的值误认成仓库。
fn split_repo<'a>(cmd: &str, args: &'a [OsString]) -> Result<(&'a Path, &'a [OsString])> {
    let default = Path::new("./anvil-vault-repo");
    let (repo, args, explicit) = match args {
        [flag, path, tail @ ..] if flag == "--repo" && !path.is_empty() => {
            (Path::new(path), tail, true)
        }
        [flag, ..] if flag == "--repo" => bail!("--repo requires a path"),
        _ => (default, args, false),
    };
    if cmd == "ctl" {
        // ctl 的载荷是变长的；子命令同名的目录可用 --repo 或 ./ 前缀消歧。
        let verb = args.first().context(USAGE)?.to_str();
        let ctl_command = |v: &str| {
            v.starts_with("world-")
                || matches!(
                    v,
                    "admin"
                        | "submit"
                        | "status"
                        | "wait"
                        | "cancel"
                        | "jobs"
                        | "health"
                        | "stop"
                        | "ensure-running"
                        | "resolve-rollback"
                )
        };
        return if explicit || verb.is_some_and(ctl_command) {
            Ok((repo, args))
        } else if args
            .get(1)
            .and_then(|a| a.to_str())
            .is_some_and(ctl_command)
        {
            Ok((Path::new(&args[0]), &args[1..]))
        } else {
            bail!(USAGE)
        };
    }
    let required = match cmd {
        "init" | "list" | "verify" | "scrub" | "space" | "compact" | "rebuild-index"
        | "repair-mirror" => 0,
        "backup" | "snapshot-info" | "delete" | "start" | "serve" => 1,
        "restore" | "delete-range" | "prime-import-db" => 2,
        _ => bail!(USAGE),
    };
    let count = args
        .iter()
        .take_while(|arg| !arg.as_encoded_bytes().starts_with(b"--"))
        .count();
    if count == required {
        Ok((repo, args))
    } else if !explicit && count == required + 1 {
        Ok((Path::new(&args[0]), &args[1..]))
    } else {
        bail!(USAGE)
    }
}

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
        println!("{USAGE}");
        return Ok(());
    }
    let cmd = args[0].to_str().context("invalid command")?;
    let (repo, args) = split_repo(cmd, &args[1..])?;
    if matches!(cmd, "start" | "serve" | "ctl") {
        let result = daemon::command(cmd, repo, args);
        if cmd == "serve" && metrics::enabled() {
            metrics::report();
        }
        return result;
    }
    if cmd == "init" && args.is_empty() {
        store::init(repo)?;
        repo_log::record(repo, "INFO", format_args!("op=init done"));
        return Ok(());
    }
    store::check_index_header(repo)?;
    store::require_layout(repo)?;
    repo_log::operation(repo, cmd, || run_command(cmd, repo, args))
}

fn run_command(cmd: &str, repo: &Path, args: &[OsString]) -> Result<()> {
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
                    | "prime-import-db"
                    | "rebuild-index"
            ),
        )?
    };
    if cmd == "rebuild-index" && args.is_empty() {
        return volume::rebuild(repo);
    }
    let mut db = store::open(repo)?;
    let number = |i: usize| -> Result<i64> { Ok(args[i].to_str().context("invalid id")?.parse()?) };
    match (cmd, args.len()) {
        ("prime-import-db", 2 | 4 | 6) => {
            let mut memory = None;
            let mut cache = None;
            for [flag, value] in args[2..].as_chunks::<2>().0 {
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
            let source = Path::new(&args[0]).canonicalize()?;
            let source = if source.is_file() {
                source
                    .parent()
                    .context("database path has no parent")?
                    .to_path_buf()
            } else {
                source
            };
            let cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            prime_import::run(
                &mut db,
                repo,
                &source,
                key_arg(args, 1)?,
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
        ("backup", 1..) => {
            let mut cfg = codec::Options::parse(&fs::read_to_string(repo.join("vault.conf"))?)?;
            cfg.strict = false;
            let mut kind = store::SnapshotKind::Manual;
            let mut note = "";
            let mut extras = Vec::new();
            let mut flags = args[1..].iter();
            while let Some(flag) = flags.next() {
                match flag.to_str() {
                    Some("--world") => extras.push(std::path::PathBuf::from(
                        flags.next().context("--world needs a directory")?,
                    )),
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
            let (world, extras) = if extras.is_empty() {
                (std::path::PathBuf::from(&args[0]), extras)
            } else {
                daemon::worlds::validate(repo, (&args[0]).into(), extras)?
            };
            let id = backup::tracked(
                &mut db,
                repo,
                &world,
                cfg,
                backup::Tracking {
                    extra_worlds: &extras,
                    ..Default::default()
                },
                store::SnapshotMetadata::new(kind, note)?,
            )?;
            repo_log::record(repo, "INFO", format_args!("op=backup snapshot={id}"));
            println!("{id}");
            if cfg.strict {
                eprintln!("verified reachable content and committed snapshot {id}");
            } else {
                eprintln!("committed snapshot {id} (reused content not reverified)");
            }
        }
        ("list", 0) => maintenance::snapshots(&db, 1, i64::MAX, |id, ts, _| {
            println!("{id}\t{ts}");
            Ok(())
        })?,
        ("snapshot-info", 1) => {
            let snapshot = store::snapshot_info(&db, number(0)?)?;
            println!("{}", snapshot.record());
        }
        ("restore", 2) => restore::run(&mut db, repo, number(0)?, Path::new(&args[1]))?,
        ("restore", 3) if args[2] == "--durable" => {
            restore::restore(&mut db, repo, number(0)?, Path::new(&args[1]), true)?
        }
        ("delete", 1) | ("delete-range", 2) => {
            let lo = number(0)?;
            let hi = if args.len() == 2 { number(1)? } else { lo };
            println!("deleted {}", maintenance::delete(&mut db, lo, hi)?);
        }
        ("verify", 0 | 2) => {
            let memory = if args.len() == 2 {
                anyhow::ensure!(args[0] == "--memory-mib", USAGE);
                Some(usize::try_from(number(1)?)?)
            } else {
                None
            };
            let (s, o) = maintenance::verify_with_resources(
                &mut db,
                resources::WorkerBudget::new(memory, None)?,
            )?;
            println!("verified {s} snapshots, {o} objects");
        }
        ("scrub", 0) => println!("{}", volume::scrub(&db)?),
        ("compact", 0) => volume::compact(&mut db)?,
        ("repair-mirror", 0) => volume::repair_mirror(&db)?,
        ("space", 0) => {
            #[cfg(unix)]
            store::warn_permissions(repo)?;
            println!("{}", volume::space(&db)?);
        }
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
