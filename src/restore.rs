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
    path::Path,
};

fn write_file(
    db: &Connection,
    file: &mut File,
    kind: u8,
    page: &[u8],
    depth: u16,
    written: &mut u64,
) -> Result<()> {
    ensure!(depth < 20, "file manifest too deep");
    if kind == DATA {
        file.write_all(page)?;
        *written += page.len() as u64;
        return Ok(());
    }
    ensure!(matches!(kind, FILE | FILE_INDEX), "expected file manifest");
    // Bytes already restored are a lower bound on save size, even without trusting a size hint.
    let workers = ((*written / (16 << 20)) + 1).min(4) as usize;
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
        write_file(db, file, child, &bytes, depth + 1, written)
    })
}
fn directory(
    db: &Connection,
    path: &Path,
    kind: u8,
    page: &[u8],
    depth: u16,
    page_depth: u8,
    written: &mut u64,
) -> Result<()> {
    ensure!(depth <= 128 && page_depth < 20, "directory too deep");
    ensure!(matches!(kind, DIR | DIR_INDEX), "expected directory");
    tree::children(page, kind, |name, key| {
        let (child, bytes) = store::load(db, &key)?;
        ensure!(tree::legal_edge(kind, child), "invalid directory edge");
        if let Some(name) = name {
            let dest = path.join(name);
            match child {
                DIR | DIR_INDEX => {
                    fs::create_dir(&dest)?;
                    directory(db, &dest, child, &bytes, depth + 1, 0, written)
                }
                DATA | FILE | FILE_INDEX => {
                    let mut file = File::create_new(&dest)?;
                    write_file(db, &mut file, child, &bytes, 0, written)?;
                    file.flush()?;
                    Ok(())
                }
                _ => bail!("unexpected child type"),
            }
            .with_context(|| dest.display().to_string())
        } else {
            directory(db, path, child, &bytes, depth, page_depth + 1, written)
        }
    })
}
pub fn run(db: &mut Connection, repo: &Path, id: i64, out: &Path) -> Result<()> {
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
    let tx = db.transaction()?;
    let root: Key = store::snapshot(&tx, id)?;
    let (kind, page) = store::load(&tx, &root)?;
    let tmp = tempfile::Builder::new()
        .prefix(".anvil-restore-")
        .tempdir_in(&parent)?;
    directory(&tx, tmp.path(), kind, &page, 0, 0, &mut 0)?;
    tx.commit()?;
    absent(&out)?;
    // The staging tree and destination share a filesystem. Nothing at the destination is opened for writing.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        tmp.path(),
        rustix::fs::CWD,
        &out,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fs::rename(tmp.path(), &out)?;
    let _ = tmp.keep();
    Ok(())
}
