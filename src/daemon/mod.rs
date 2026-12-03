mod ipc;
mod peer;
mod queue;
use crate::{backup, codec::Options, maintenance, repo_log, restore, store, tracking::Tracker};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

// 每个服务实例只唤醒自己的线程。先取代数再查数据库，覆盖查询和休眠之间的提交。
#[derive(Default)]
struct Changes {
    generation: Mutex<u64>,
    changed: Condvar,
}
impl Changes {
    fn generation(&self) -> u64 {
        *self.generation.lock().unwrap()
    }
    fn notify(&self) {
        let mut value = self.generation.lock().unwrap();
        *value = value.wrapping_add(1);
        self.changed.notify_all();
    }
    fn wait(&self, seen: u64, timeout: Duration) {
        let guard = self.generation.lock().unwrap();
        drop(
            self.changed
                .wait_timeout_while(guard, timeout, |value| *value == seen)
                .unwrap(),
        );
    }
}

const ROLLBACK_DISABLED: &str = "rollback disabled (--no-rollback)";

fn singleton(repo: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(repo.join("service.lock"))?;
    f.try_lock()
        .context("service already running or lock unavailable")?;
    Ok(f)
}
fn setting(db: &Connection, k: &str) -> Result<String> {
    Ok(db.query_row("SELECT v FROM settings WHERE k=?", [k], |r| r.get(0))?)
}
fn read_receipt(db: &Connection, request: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT result FROM service_receipts WHERE request=?",
            [request],
            |r| r.get(0),
        )
        .optional()?)
}

#[derive(Debug)]
struct Unconfirmed;
impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("publication unconfirmed; inspect CURRENT and rebuild-index before retrying")
    }
}

fn finish_mutation<T: ToString>(
    db: &Connection,
    repo: &Path,
    request: &str,
    result: Result<T>,
    warning: &mut Option<String>,
) -> Result<String> {
    let error = match result {
        Ok(value) => return Ok(value.to_string()),
        Err(error) => error,
    };
    // 仍持有原写锁。SQLite 可能先于 CURRENT 提交；可读到目录也不能替代失败的目录落盘。
    let confirmed = || -> Result<Option<String>> {
        crate::volume::check_catalog(db)?;
        let record = read_receipt(db, request)?;
        if record.is_some() {
            restore::sync_directory(repo)?;
        }
        Ok(record)
    };
    match confirmed() {
        Ok(Some(value)) => {
            *warning = Some(format!(
                "published; maintenance requires attention: {error:#}"
            ));
            Ok(value)
        }
        Ok(None) => Err(error),
        Err(check) => Err(check.context(format!("{error:#}")).context(Unconfirmed)),
    }
}

fn warn(repo: &Path, q: &Connection, id: &str, warning: &str) -> Result<()> {
    q.execute(
        "INSERT INTO job_warnings VALUES(?,?) ON CONFLICT(req) DO UPDATE SET warning=job_warnings.warning || char(10) || excluded.warning",
        [id, warning],
    )?;
    repo_log::record(repo, "WARN", format_args!("request={id} {warning}"));
    Ok(())
}
fn reconcile(q: &Connection, repo: &Path, instance: &str) -> Result<()> {
    let _lock = store::job_lock(repo, false)?;
    let db = store::open(repo)?;
    let mut st = q.prepare("SELECT req,op,state FROM jobs WHERE state='running' OR (state IN ('uncertain','failed') AND (op LIKE 'backup%' OR op LIKE 'delete%'))")?;
    let jobs = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mirror_warning = std::sync::OnceLock::new();
    for (id, op, state) in jobs {
        let record = read_receipt(&db, &format!("{instance}:{id}"))?;
        if let Some(r) = record {
            restore::sync_directory(repo)?;
            let mirror = mirror_warning.get_or_init(|| crate::volume::check_mirror(repo).err());
            let tx = q.unchecked_transaction()?;
            if let Some(err) = mirror {
                warn(
                    repo,
                    &tx,
                    &id,
                    &format!("published; metadata mirror needs repair: {err:#}"),
                )?;
            } else if state != "running" || op.starts_with("delete") {
                warn(
                    repo,
                    &tx,
                    &id,
                    "published receipt recovered; inspect prior maintenance failure; use compact for pending reclamation",
                )?;
            }
            queue::finish(&tx, &id, "done", &r)?;
            tx.commit()?;
        } else if state == "failed" {
            continue; // 既有的发布前失败保留原始诊断，不重放请求或依赖任务。
        } else if op.starts_with("rollback ") {
            // serve checks the switch fence first. Java keeps the server stopped.
            queue::finish(
                q,
                &id,
                "queued",
                "retry before switch; reuse committed protection",
            )?;
        } else if op.starts_with("backup") || op.starts_with("delete") {
            queue::finish(q, &id, "failed", "interrupted before repository commit")?;
        } else {
            queue::finish(
                q,
                &id,
                "uncertain",
                "interrupted; inspect output before issuing a new request",
            )?;
        }
    }
    Ok(())
}
struct Service {
    last_io: backup::LiveIo,
    repo: PathBuf,
    world: PathBuf,
    instance: String,
    allow_rollback: bool,
    tracker: Tracker,
    parents: store::RegionParents,
}
impl Service {
    fn output(&self, tag: &str, id: &str) -> PathBuf {
        self.world
            .with_file_name(format!(".anvil-{tag}-{}-{id}", self.instance))
    }
    fn run(
        &mut self,
        q: &Connection,
        id: &str,
        command: &str,
        warning: &mut Option<String>,
    ) -> Result<String> {
        let args: Vec<_> = command.split(' ').collect();
        let op = args[0];
        if op == "watch" {
            let (cache_bytes, cache_hits) = self.parents.resident_stats();
            return Ok(format!(
                "tracking={} notifications={} batches={} cached_files={} last_read_bytes={} last_reused_bytes={} last_reused_files={} mca_cache_bytes={cache_bytes} mca_cache_hits={cache_hits} {}",
                self.tracker.mode(),
                self.tracker.listening(),
                self.tracker.batches,
                self.tracker.live(),
                self.tracker.read_bytes,
                self.tracker.reused_bytes,
                self.tracker.reused_files,
                self.last_io
            ));
        }
        if op == "stop" {
            return Ok("drained".into());
        }
        let writes = op.starts_with("backup")
            || op.starts_with("delete")
            || matches!(
                op,
                "compact" | "repair-mirror" | "rebuild-index" | "rollback"
            );
        let _lock = store::job_lock(&self.repo, writes)?;
        if op == "rebuild-index" {
            self.tracker.reset();
            self.parents = store::RegionParents::for_service();
            crate::volume::rebuild(&self.repo)?;
            return Ok("rebuilt and verified".into());
        }
        let mut db = store::open(&self.repo)?;
        let request = format!("{}:{id}", self.instance);
        if op.starts_with("backup") {
            self.last_io = backup::LiveIo::default();
            ensure!(
                args.len() == 1 || args.len() == 3,
                "invalid backup metadata arguments"
            );
            ensure!(
                self.world.canonicalize()? == self.world,
                "world path replaced by link"
            );
            let metadata = if args.len() == 3 {
                queue::snapshot_metadata(args[1], args[2])?
            } else {
                store::SnapshotMetadata::manual()
            };
            let mut cfg = Options::parse(&fs::read_to_string(self.repo.join("vault.conf"))?)?;
            cfg.strict = op.ends_with("strict");
            if op.contains("full") {
                self.tracker.reset();
            }
            let pack_bytes = |db: &Connection| {
                db.query_one("SELECT coalesce(sum(bytes),0) FROM packs", [], |r| {
                    r.get::<_, u64>(0)
                })
            };
            let before_bytes = pack_bytes(&db).ok();
            let start = crate::metrics::online_sample();
            let result = backup::tracked(
                &mut db,
                &self.repo,
                &self.world,
                cfg,
                backup::Tracking {
                    io: Some(&self.last_io),
                    tracker: Some(&mut self.tracker),
                    parents: Some(&mut self.parents),
                    request: Some(&request),
                    live_world: true,
                    // 在仓库发布前落入服务队列，崩溃后按原请求恢复成功回执时也能查询告警。
                    on_source_warning: Some(&|message| warn(&self.repo, q, id, message)),
                },
                metadata,
            );
            if let (Some(before), Some(after)) = (start, crate::metrics::online_sample()) {
                let [capture, wait, recipe, outer, score, commit, lookahead] =
                    std::array::from_fn(|i| after[i] - before[i]);
                eprintln!(
                    "online_stats request={id} capture_us={capture} region_wait_us={wait} recipe_us={recipe} outer_us={outer} score_us={score} commit_us={commit} lookaheads={lookahead}"
                );
            }
            // 展示数据只绑定这次请求。统计失败或发布中断时，世界回执仍走原来的确认流程。
            if let Ok(sid) = &result
                && let Some(before) = before_bytes
                && let Some(growth) = pack_bytes(&db)
                    .ok()
                    .and_then(|after| after.checked_sub(before))
            {
                let (files, bytes) = self.last_io.totals();
                let report = format!("{id} {sid} {files} {bytes} {growth}");
                if let Err(e) = q.execute(
                    "INSERT OR REPLACE INTO settings VALUES('last_backup_report',?)",
                    [report],
                ) {
                    repo_log::record(
                        &self.repo,
                        "WARN",
                        format_args!("request={id} backup report: {e}"),
                    );
                }
            }
            if result.is_err() {
                self.parents = store::RegionParents::for_service();
                self.tracker.reset();
            }
            return finish_mutation(&db, &self.repo, &request, result, warning);
        }
        if matches!(
            op,
            "verify"
                | "verify-detail"
                | "scrub"
                | "restore"
                | "restore-durable"
                | "rollback"
                | "compact"
                | "delete"
                | "delete-range"
        ) {
            self.parents = store::RegionParents::for_service();
        }
        match args.as_slice() {
            ["list", cursor] => {
                let mut lines = Vec::new();
                maintenance::page(&db, cursor.parse()?, 256, |info| {
                    lines.push(format!("{}\t{}", info.id, info.created));
                    Ok(())
                })?;
                Ok(lines.join("\n"))
            }
            ["scrub"] => crate::volume::scrub(&db),
            ["verify-detail"] => {
                // 复用任务等待回执传递阶段，终态由 worker 统一覆盖。展示失败不影响校验。
                let progress = |message: &str| {
                    let _ = q.execute(
                        "UPDATE jobs SET result=? WHERE req=? AND state='running'",
                        [message, id],
                    );
                };
                let (s, o) = maintenance::verify_reporting(
                    &mut db,
                    crate::resources::WorkerBudget::new(None, None)?,
                    Some(&progress),
                )?;
                let (packs, bytes): (u64, u64) = db.query_one(
                    "SELECT count(*),coalesce(sum(bytes),0) FROM packs",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                Ok(format!(
                    "snapshots={s} objects={o} packs={packs} pack_bytes={bytes}"
                ))
            }
            ["verify"] => {
                let (s, o) = maintenance::verify(&mut db)?;
                Ok(format!("snapshots={s} objects={o}"))
            }
            ["compact"] => {
                crate::volume::compact(&mut db)?;
                Ok("compacted".into())
            }
            ["repair-mirror"] => {
                crate::volume::repair_mirror(&db)?;
                Ok("mirror repaired".into())
            }
            ["space"] => crate::volume::space(&db),
            ["delete", n] | ["delete-range", n, _] => {
                let lo = queue::number(n)?;
                let hi = args
                    .get(2)
                    .map(|v| queue::number(v))
                    .transpose()?
                    .unwrap_or(lo);
                self.tracker.reset();
                let result = maintenance::delete_request(&mut db, lo, hi, Some(&request));
                finish_mutation(&db, &self.repo, &request, result, warning)
            }
            ["restore" | "restore-durable", n] => {
                let out = self.output("out", id);
                restore::restore(
                    &mut db,
                    &self.repo,
                    queue::number(n)?,
                    &out,
                    op == "restore-durable",
                )?;
                Ok(out.display().to_string())
            }
            ["rollback", n] => {
                // 入队后可能以另一策略重新启动；执行前仍须核对本次启动的策略。
                ensure!(self.allow_rollback, ROLLBACK_DISABLED);
                self.tracker.reset();
                ensure!(
                    self.world.canonicalize()? == self.world,
                    "world path replaced"
                );
                let target = queue::number(n)?;
                store::snapshot(&db, target)?;
                let guard_key = format!("{request}:protection");
                let mut cfg = Options::parse(&fs::read_to_string(self.repo.join("vault.conf"))?)?;
                let (protection, fresh) = if let Some(existing) = read_receipt(&db, &guard_key)? {
                    let guard = queue::number(&existing)?;
                    let root = store::snapshot(&db, guard)
                        .context("protection snapshot no longer exists")?;
                    maintenance::strict_root(
                        &db,
                        root,
                        0,
                        crate::resources::WorkerBudget::restore_workers(&self.repo),
                    )?;
                    (guard, false)
                } else {
                    cfg.strict = true;
                    let guard = backup::tracked(
                        &mut db,
                        &self.repo,
                        &self.world,
                        cfg,
                        backup::Tracking {
                            request: Some(&guard_key),
                            ..Default::default()
                        },
                        store::SnapshotMetadata::new(
                            store::SnapshotKind::RollbackProtection,
                            format!("Protection before rollback request {id} to snapshot {target}"),
                        )?,
                    )
                    .context("cannot commit strict protection snapshot; world untouched")?;
                    (guard, true)
                };
                let receipt = format!("target={target} protection={protection}");
                // Visible even if the process dies between renames. Running is not a restart grant.
                queue::finish(q, id, "running", &receipt)?;
                repo_log::record(
                    &self.repo,
                    "INFO",
                    format_args!("request={id} op=rollback {receipt}"),
                );
                #[cfg(test)]
                tests::checkpoint("after-protection");
                let stage = self.output("stage", id);
                let old = self.output("old", id);
                self.tracker = Tracker::default();
                let result = (|| -> Result<()> {
                    if cfg.rollback_in_place {
                        return restore::inplace::apply(
                            &mut db,
                            &self.world,
                            protection,
                            target,
                            fresh,
                            crate::resources::WorkerBudget::restore_workers(&self.repo),
                            || peer::intent(q, id),
                        );
                    }
                    let source = if fresh {
                        backup::OfflineSource::new(&self.world).ok()
                    } else {
                        None
                    };
                    restore::restore_with_source(
                        &mut db,
                        &self.repo,
                        target,
                        &stage,
                        true,
                        source.as_ref(),
                    )?;
                    drop(source);
                    backup::absent(&old)?;
                    ensure!(
                        self.world.canonicalize()? == self.world && stage.canonicalize()? == stage,
                        "world or staged directory replaced"
                    );
                    let parent = self.world.parent().context("world parent")?;
                    // Do not guess which name survived an interruption. Both trees are retained.
                    peer::intent(q, id)?;
                    restore::rename_new(&self.world, &old)?;
                    restore::sync_directory(parent)?;
                    #[cfg(test)]
                    tests::checkpoint("between-renames");
                    restore::rename_new(&stage, &self.world)?;
                    restore::sync_directory(parent)
                })();
                self.tracker = Tracker::open(&self.world);
                result.with_context(|| receipt.clone())?;
                Ok(receipt)
            }
            _ => bail!("invalid persisted operation"),
        }
    }
}
fn resolve_locked(repo: &Path, id: &str) -> Result<()> {
    queue::valid_id(id)?;
    let mut db = queue::open(repo, false)?;
    ensure!(
        peer::fence(&db)?.as_deref() == Some(id),
        "no matching switch intent"
    );
    let world = PathBuf::from(setting(&db, "world")?);
    ensure!(
        world.is_dir() && world.canonicalize()? == world,
        "restore the desired real world directory first"
    );
    restore::sync_directory(world.parent().context("world parent")?)?;
    let tx = db.transaction()?;
    ensure!(tx.execute("UPDATE jobs SET state='uncertain',result=result || '; operator selected world; verify before retry' WHERE req=?", [id])? == 1, "missing rollback job");
    peer::clear(&tx, id)?;
    tx.commit()?;
    Ok(())
}
#[cfg(windows)]
#[allow(unsafe_code)]
fn detach_caller_pipes() -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    };
    // A caller using ProcessBuilder/capture_output must see EOF when `start` exits.
    // Its inherited pipe ends are distinct from the child's explicit readiness pipe.
    for h in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if unsafe { GetFileType(h) } == FILE_TYPE_PIPE
            && unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}
fn start(repo: &Path, args: &[OsString]) -> Result<String> {
    let log = repo_log::open(repo).context("open service.log for daemon diagnostics")?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("serve")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        detach_caller_pipes()?;
        cmd.creation_flags(0x08000000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let mut ready = String::new();
    BufReader::new(child.stdout.take().context("startup pipe")?).read_line(&mut ready)?;
    if !ready.starts_with("AV1\t-\tready\t") {
        let exit = child.wait()?;
        bail!(
            "server startup failed ({exit}); see {}",
            repo.join(repo_log::FILE).display()
        );
    }
    Ok(ready)
}
fn offline_command(args: &[&str]) -> bool {
    let args = match args {
        ["admin", _, tail @ ..] => tail,
        _ => args,
    };
    matches!(
        args,
        ["health" | "jobs" | "stop"] | ["resolve-rollback" | "status", _] | ["wait", _, ..]
    )
}
fn dispatch(
    repo: &Path,
    args: &[&str],
    out: &mut dyn Write,
    rollback_policy: Option<bool>,
    changes: &Changes,
) -> Result<()> {
    let online = rollback_policy.is_some();
    if !online && args == ["stop"] {
        writeln!(out, "AV1\t-\toffline\t")?;
        return Ok(());
    }
    let mut db = queue::open(repo, false)?;
    let args = if let ["admin", inst, operation @ ..] = args {
        peer::instance(&db, inst)?;
        ensure!(
            matches!(
                operation,
                ["jobs" | "health"] | ["cancel" | "resolve-rollback", _]
            ),
            "invalid admin control"
        );
        operation
    } else {
        args
    };
    match args {
        ["resolve-rollback", id] => {
            ensure!(!online, "stop daemon before resolving rollback");
            resolve_locked(repo, id)?;
            writeln!(out, "AV1\t{id}\tresolved\toperator-confirmed world")?;
            Ok(())
        }
        ["ensure-running", inst] if online => {
            peer::instance(&db, inst)?;
            if setting(&db, "accepting")? == "0" {
                writeln!(out, "draining")?;
                Ok(())
            } else {
                peer::control(
                    out,
                    &mut db,
                    repo,
                    &["world-info"],
                    rollback_policy.unwrap(),
                    changes,
                )
            }
        }
        ["health"] => {
            let state = if online { "online" } else { "offline" };
            writeln!(
                out,
                "AV1\t-\t{state}\trollback_fence={}",
                peer::fence(&db)?.as_deref().unwrap_or("-")
            )?;
            Ok(())
        }
        [x, ..] if x.starts_with("world-") => peer::control(
            out,
            &mut db,
            repo,
            args,
            rollback_policy.context("world command requires a live daemon")?,
            changes,
        ),
        ["wait", id, ..] if !online => queue::control(out, &mut db, &["status", id], changes),
        _ => queue::control(out, &mut db, args, changes),
    }
}
pub fn command(cmd: &str, repo: &Path, args: &[OsString]) -> Result<()> {
    let repo = repo.canonicalize()?;
    store::require_layout(&repo)?;
    store::check_index_header(&repo)?;
    // 只拒绝标记，不打开旧队列检查或接管授权；包括离线 ctl 和尚未写日志的 start。
    for marker in ["service-v1.db", "rollback.pending"] {
        backup::absent(&repo.join(marker))
            .with_context(|| format!("unsupported service state: {marker}"))?;
    }
    if matches!(cmd, "start" | "serve") {
        let _lock = store::job_lock(&repo, false)?;
        store::open(&repo)?;
    }
    let text = args
        .iter()
        .map(|x| x.to_str().context("expected UTF-8 argument"))
        .collect::<Result<Vec<_>>>()?;
    if cmd == "ctl" {
        let mut out = std::io::stdout().lock();
        if let ["ensure-running", inst] = text.as_slice() {
            // 服务可能刚开始监听，或仍在排空上一轮 stop。只在取得进程锁后尝试启动。
            let since = std::time::Instant::now();
            loop {
                if singleton(&repo).is_ok() {
                    // 子进程在自己的独占锁内复核实例和启动策略。并发启动由该锁裁决。
                    if let Err(err) = start(&repo, &[OsString::from(inst), "--resume".into()])
                        && singleton(&repo).is_ok()
                    {
                        return Err(err);
                    }
                }
                match ipc::call(&repo, &text) {
                    Ok(reply) if reply != b"draining\n" => return Ok(out.write_all(&reply)?),
                    Err(e) if e.downcast_ref::<std::io::Error>().is_none() => return Err(e),
                    _ => (),
                }
                ensure!(
                    since.elapsed() < Duration::from_secs(10),
                    "service still starting or draining"
                );
                thread::sleep(Duration::from_millis(100));
            }
        }
        // 只有确认服务已停止并持有独占锁时，才能直接检查持久回执或解除回滚阻断。
        if offline_command(&text)
            && let Ok(_lock) = singleton(&repo)
        {
            return dispatch(&repo, &text, &mut out, None, &Changes::default());
        }
        return match ipc::call(&repo, &text) {
            Ok(reply) => Ok(out.write_all(&reply)?),
            Err(err)
                if offline_command(&text) && err.downcast_ref::<std::io::Error>().is_some() =>
            {
                // stop 已持久提交时监听器可能刚关闭，等服务释放锁再读终态。
                for _ in 0..25 {
                    if let Ok(_lock) = singleton(&repo) {
                        return dispatch(&repo, &text, &mut out, None, &Changes::default());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err)
            }
            Err(err) => Err(err),
        };
    }
    if cmd == "start" {
        ensure!(
            matches!(
                text.as_slice(),
                [_] | [_, "--no-rollback" | "--allow-rollback"]
            ),
            "invalid start arguments"
        );
        print!("{}", start(&repo, args)?);
        return Ok(());
    }
    repo_log::operation(&repo, "serve", || serve(&repo, &text))
}

fn serve(repo: &Path, text: &[&str]) -> Result<()> {
    let repo = repo.to_path_buf();
    let _owner = singleton(&repo)?;
    let resume = matches!(text, [_, "--resume"]);
    let mut q = queue::open(&repo, !resume)?;
    let (world, allow_rollback) = match text {
        [inst, "--resume"] => {
            peer::instance(&q, inst)?;
            // 旧服务只记录了世界路径。无法还原其启动开关时，从只备份模式启动。
            let policy: Option<String> = q
                .query_row("SELECT v FROM settings WHERE k='allow_rollback'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            let allow = match policy.as_deref() {
                Some("1") => true,
                None | Some("0") => false,
                _ => bail!("invalid saved rollback policy"),
            };
            (PathBuf::from(setting(&q, "world")?), allow)
        }
        [world] | [world, "--allow-rollback"] => (PathBuf::from(world), true),
        [world, "--no-rollback"] => (PathBuf::from(world), false),
        _ => bail!("invalid serve arguments"),
    };
    if let Some(id) = peer::fence(&q)? {
        bail!(
            "interrupted rollback {id}; keep server stopped, recover the selected world, then ctl resolve-rollback {id}"
        );
    }
    let world = world.canonicalize()?;
    ensure!(
        world.is_dir()
            && world.parent().is_some()
            && !world.starts_with(&repo)
            && !repo.starts_with(&world),
        "invalid world or overlapping repository"
    );
    q.execute(
        "INSERT OR IGNORE INTO settings VALUES('world',?)",
        [world.to_str().context("non-UTF8 world")?],
    )?;
    ensure!(
        Path::new(&setting(&q, "world")?) == world,
        "queue bound to a different world"
    );
    let instance = setting(&q, "instance")?;
    reconcile(&q, &repo, &instance)?;
    q.execute("INSERT OR REPLACE INTO settings VALUES('accepting',CASE WHEN EXISTS(SELECT 1 FROM jobs WHERE op='stop' AND state='queued') THEN '0' ELSE '1' END)",[])?;
    let mut s = Service {
        last_io: backup::LiveIo::default(),
        tracker: Tracker::open(&world),
        parents: store::RegionParents::for_service(),
        repo,
        world,
        instance,
        allow_rollback,
    };
    let changes = Arc::new(Changes::default());
    let _ipc = ipc::Server::start(&s.repo, allow_rollback, changes.clone())?;
    q.execute(
        "INSERT OR REPLACE INTO settings VALUES('allow_rollback',?)",
        [if allow_rollback { "1" } else { "0" }],
    )?;
    repo_log::record(&s.repo, "INFO", format_args!("op=serve ready"));
    println!("AV1\t-\tready\t{}", std::process::id());
    std::io::stdout().flush()?;
    loop {
        let seen = changes.generation();
        s.tracker.poll();
        if let Some((id, op)) = queue::claim(&mut q, &changes)? {
            let started = std::time::Instant::now();
            let verb = op.split(' ').next().unwrap_or(&op);
            if verb != "watch" {
                repo_log::record(
                    &s.repo,
                    "INFO",
                    format_args!("request={id} op={verb} started"),
                );
            }
            let mut warning = None;
            match s.run(&q, &id, &op, &mut warning) {
                Ok(result) => {
                    #[cfg(test)]
                    tests::checkpoint("before-job-result");
                    let tx = q.transaction()?;
                    if let Some(warning) = warning {
                        warn(&s.repo, &tx, &id, &warning)?;
                    }
                    queue::finish(&tx, &id, "done", &result)?;
                    if op.starts_with("rollback ") {
                        peer::clear(&tx, &id)?;
                    }
                    tx.commit()?;
                    changes.notify();
                    if verb != "watch" {
                        let summary = if verb.starts_with("backup") {
                            format!(" snapshot={result}")
                        } else if verb == "rollback" {
                            format!(" {result}")
                        } else {
                            String::new()
                        };
                        repo_log::record(
                            &s.repo,
                            "INFO",
                            format_args!(
                                "request={id} op={verb} done elapsed_ms={}{summary}",
                                started.elapsed().as_millis()
                            ),
                        );
                    }
                }
                Err(e) => {
                    if peer::fence(&q)?.is_some() {
                        queue::finish(&q, &id, "uncertain", &format!("{e:#}"))?;
                        changes.notify();
                        repo_log::record(
                            &s.repo,
                            "ERROR",
                            format_args!("request={id} op={verb} uncertain {e:#}"),
                        );
                        return Err(e.context("rollback fenced; no reload permission issued"));
                    }
                    let state = if e.is::<Unconfirmed>()
                        || (op.starts_with("restore") && s.output("out", &id).try_exists()?)
                    {
                        "uncertain"
                    } else {
                        "failed"
                    };
                    queue::finish(&q, &id, state, &format!("{e:#}"))?;
                    changes.notify();
                    repo_log::record(
                        &s.repo,
                        "ERROR",
                        format_args!(
                            "request={id} op={verb} {state} elapsed_ms={} {e:#}",
                            started.elapsed().as_millis()
                        ),
                    );
                }
            }
            if op == "stop" {
                break;
            }
        } else {
            // 保留空闲时的目录监听轮询周期。
            changes.wait(seen, Duration::from_millis(75));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn inplace_checkpoint() {
    tests::checkpoint("during-inplace");
}

#[cfg(test)]
mod tests;
