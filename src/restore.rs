use crate::{
    backup::absent,
    store::{self, Key},
    tree::{self, DATA, DIR, DIR_INDEX, FILE, FILE_INDEX},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

fn write_file(
    db: &Connection,
    file: &mut File,
    kind: u8,
    page: &[u8],
    depth: u16,
    written: &mut u64,
    max_workers: usize,
) -> Result<()> {
    ensure!(depth < 20, "file manifest too deep");
    if kind == DATA {
        file.write_all(page)?;
        *written += page.len() as u64;
        return Ok(());
    }
    ensure!(matches!(kind, FILE | FILE_INDEX), "expected file manifest");
    // Bytes already restored are a lower bound on save size, even without trusting a size hint.
    let workers = (((*written / (16 << 20)) + 1).min(4) as usize).min(max_workers);
    if kind == FILE && workers > 1 {
        let mut keys = Vec::new();
        tree::children(page, FILE, |_, key| {
            keys.push(key);
            Ok(())
        })?;
        for group in keys.chunks(workers) {
            std::thread::scope(|scope| -> Result<()> {
                let mut jobs = Vec::with_capacity(group.len());
                for key in group {
                    let job = store::DecodeJob::read(db, *key)?;
                    jobs.push(scope.spawn(move || job.decode()));
                }
                for job in jobs {
                    let (child, bytes, _) = job
                        .join()
                        .map_err(|_| anyhow::anyhow!("decoder thread stopped"))??;
                    ensure!(child == DATA, "invalid file block");
                    file.write_all(&bytes)?;
                    *written += bytes.len() as u64;
                }
                Ok(())
            })?;
        }
        return Ok(());
    }
    tree::children(page, kind, |_, key| {
        let (child, bytes) = store::load(db, &key)?;
        ensure!(tree::legal_edge(kind, child), "invalid file edge");
        write_file(db, file, child, &bytes, depth + 1, written, max_workers)
    })
}
struct DirectoryPage {
    entries: std::vec::IntoIter<(Option<String>, Key)>,
    kind: u8,
    depth: usize,
    page_depth: u8,
}
impl DirectoryPage {
    fn new(kind: u8, bytes: &[u8], depth: usize, page_depth: u8) -> Result<Self> {
        tree::check_dir_depth(depth)?;
        ensure!(page_depth < 20, "directory manifest too deep");
        ensure!(matches!(kind, DIR | DIR_INDEX), "expected directory");
        let mut entries = Vec::new();
        tree::children(bytes, kind, |name, key| {
            entries.push((name.map(str::to_owned), key));
            Ok(())
        })?;
        Ok(Self {
            entries: entries.into_iter(),
            kind,
            depth,
            page_depth,
        })
    }
}
fn directory(db: &Connection, path: &Path, kind: u8, page: &[u8], workers: usize) -> Result<()> {
    // 每层只保留一个有界清单页。不要在系统栈上嵌套数据库解码、文件 I/O 和目录回调。
    let mut stack = vec![DirectoryPage::new(kind, page, 0, 0)?];
    let mut path = path.to_owned();
    let mut ordinary_written = 0;
    let mut pending_regions = 0;
    store::region_queue::run(
        workers,
        |submit| {
            while let Some(top) = stack.last_mut() {
                let Some((name, key)) = top.entries.next() else {
                    if top.depth != 0 && top.page_depth == 0 {
                        path.pop();
                    }
                    stack.pop();
                    continue;
                };
                let job = store::DecodeJob::read(db, key)?;
                if let Some(name) = &name
                    && job.is_region()
                {
                    pending_regions = submit(path.join(name), job)?;
                    continue;
                }
                let (child, bytes, _) = job.decode()?;
                ensure!(tree::legal_edge(top.kind, child), "invalid directory edge");
                if let Some(name) = name {
                    let dest = path.join(name);
                    match child {
                        DIR | DIR_INDEX => {
                            let next = DirectoryPage::new(child, &bytes, top.depth + 1, 0)
                                .with_context(|| dest.display().to_string())?;
                            fs::create_dir(&dest).with_context(|| dest.display().to_string())?;
                            path = dest;
                            stack.push(next);
                        }
                        DATA | FILE | FILE_INDEX => {
                            let mut file = File::create_new(&dest)
                                .with_context(|| dest.display().to_string())?;
                            // 避免普通块和区域队列同时各开满一组工作线程。
                            let spare = workers.saturating_sub(pending_regions).max(1);
                            write_file(
                                db,
                                &mut file,
                                child,
                                &bytes,
                                0,
                                &mut ordinary_written,
                                spare,
                            )
                            .with_context(|| dest.display().to_string())?;
                            file.flush()?;
                        }
                        _ => bail!("unexpected child type"),
                    }
                } else {
                    let next = DirectoryPage::new(child, &bytes, top.depth, top.page_depth + 1)?;
                    stack.push(next);
                }
            }
            Ok(())
        },
        |dest: PathBuf, bytes| {
            let mut file = File::create_new(&dest).with_context(|| dest.display().to_string())?;
            file.write_all(&bytes)?;
            file.flush()?;
            Ok(())
        },
    )
}
pub fn run(db: &mut Connection, repo: &Path, id: i64, out: &Path) -> Result<()> {
    restore(db, repo, id, out, false)
}

pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let handle = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS permits opening directories. FlushFileBuffers needs write access.
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0x02000000)
            .open(path)
    };
    #[cfg(not(windows))]
    let handle = File::open(path);
    handle
        .and_then(|f| f.sync_all())
        .with_context(|| format!("cannot sync directory {}", path.display()))
}

fn sync_tree(path: &Path) -> Result<()> {
    // 后序落盘：每个目录的文件和子目录都先于目录本身同步。
    let mut path = path.to_owned();
    let mut dirs = vec![fs::read_dir(&path)?];
    while let Some(dir) = dirs.last_mut() {
        match dir.next().transpose()? {
            Some(entry) if entry.file_type()?.is_dir() => {
                path.push(entry.file_name());
                dirs.push(fs::read_dir(&path)?);
            }
            Some(entry) => {
                fs::OpenOptions::new()
                    .write(true)
                    .open(entry.path())?
                    .sync_all()
                    .with_context(|| {
                        format!("cannot sync restored file {}", entry.path().display())
                    })?;
            }
            None => {
                dirs.pop();
                sync_directory(&path)?;
                path.pop();
            }
        }
    }
    Ok(())
}

pub fn restore(db: &mut Connection, repo: &Path, id: i64, out: &Path, durable: bool) -> Result<()> {
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let out = parent.join(out.file_name().context("expected new output folder")?);
    ensure!(
        !parent.starts_with(repo.canonicalize()?),
        "restore outside the repository"
    );
    absent(&out)?;
    if durable {
        sync_directory(&parent)?;
    }
    let tx = db.transaction()?;
    let root: Key = store::snapshot(&tx, id)?;
    let (kind, page) = store::load(&tx, &root)?;
    let tmp = tempfile::Builder::new()
        .prefix(".anvil-restore-")
        .tempdir_in(&parent)?;
    directory(
        &tx,
        tmp.path(),
        kind,
        &page,
        crate::resources::WorkerBudget::restore_workers(repo),
    )?;
    tx.commit()?;
    if durable {
        sync_tree(tmp.path())?;
    }
    absent(&out)?;
    // The staging tree and destination share a filesystem. Nothing at the destination is opened for writing.
    rename_new(tmp.path(), &out)?;
    let _ = tmp.keep();
    if durable {
        sync_directory(&parent).context("restore was published; final parent sync failed")?;
    }
    Ok(())
}

pub(crate) fn rename_new(from: &Path, to: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        from,
        rustix::fs::CWD,
        to,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let wide = |p: &Path| -> Result<Vec<u16>> {
            let mut name: Vec<_> = p.as_os_str().encode_wide().collect();
            ensure!(!name.contains(&0), "NUL in rename path");
            name.push(0);
            Ok(name)
        };
        let (from, to) = (wide(from)?, wide(to)?);
        // Unlike std::fs::rename, never set MOVEFILE_REPLACE_EXISTING. A competing
        // destination appearing after the initial check must survive untouched.
        #[allow(unsafe_code)]
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    fs::rename(from, to)?;
    Ok(())
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
#[test]
fn publishing_never_replaces_an_existing_destination() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = tmp.path().join("stage");
    let b = tmp.path().join("live");
    fs::write(&a, b"new")?;
    fs::write(&b, b"old")?;
    assert!(rename_new(&a, &b).is_err());
    assert_eq!(fs::read(a)?, b"new");
    assert_eq!(fs::read(b)?, b"old");
    Ok(())
}
