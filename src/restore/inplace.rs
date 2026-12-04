//! 停服后的世界由服务独占。逐项对比目标与严格保护快照，保留相同文件。
use super::{DirectoryPage, sync_tree, write_file};
use crate::{
    backup::OfflineSource,
    store::{self, Key},
    tree::{self, DATA, DIR, DIR_INDEX, FILE, FILE_INDEX},
};
use anyhow::{Context, Result, ensure};
use cap_std::fs::{Dir, OpenOptions};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::ErrorKind,
    path::{Path, PathBuf},
};

// 键为空表示目录。BTreeMap 的路径顺序让父目录在子项之前出现。
type Manifest = BTreeMap<PathBuf, Option<Key>>;
pub(super) fn manifest(db: &Connection, root: Key) -> Result<Manifest> {
    let (kind, page) = store::load(db, &root)?;
    let mut stack = vec![(PathBuf::new(), DirectoryPage::new(kind, &page, 0, 0)?)];
    let mut entries = Manifest::new();
    let mut query = db.prepare_cached("SELECT kind FROM objects WHERE key=?")?;
    while let Some((dir, page)) = stack.last_mut() {
        let Some((name, key)) = page.entries.next() else {
            stack.pop();
            continue;
        };
        let kind = query.query_row([key], |row| row.get::<_, u8>(0))?;
        ensure!(tree::legal_edge(page.kind, kind), "invalid directory edge");
        let is_dir = matches!(kind, DIR | DIR_INDEX);
        let (path, depth, index_depth) = if let Some(name) = name {
            let path = dir.join(name);
            ensure!(
                entries
                    .insert(path.clone(), (!is_dir).then_some(key))
                    .is_none(),
                "duplicate snapshot path: {}",
                path.display()
            );
            (path, page.depth + 1, 0)
        } else {
            (dir.clone(), page.depth, page.page_depth + 1)
        };
        if is_dir {
            let (_, raw) = store::load(db, &key)?;
            stack.push((path, DirectoryPage::new(kind, &raw, depth, index_depth)?));
        }
    }
    Ok(entries)
}

// 精确核对目录项，避免静默保留保护快照之外的文件，亦可检测大小写别名。
fn check_names(source: &OfflineSource, expected: &Manifest) -> Result<()> {
    let mut count = 0;
    for path in std::iter::once(Path::new("")).chain(
        expected
            .iter()
            .filter_map(|(p, k)| k.is_none().then_some(p.as_path())),
    ) {
        for entry in source.directory(path)?.entries()? {
            let entry = entry?;
            let name = path.join(entry.file_name());
            let ty = entry.file_type()?;
            ensure!(
                expected.get(&name).is_some_and(|k| if k.is_none() {
                    ty.is_dir()
                } else {
                    ty.is_file()
                }),
                "unexpected world entry: {}",
                name.display()
            );
            count += 1;
        }
    }
    ensure!(count == expected.len(), "world entries missing");
    Ok(())
}

// 一个文件解码并刷盘后才发布。独立的新文件可避免写穿现有硬链接。
fn put_file(db: &Connection, dir: &Dir, name: &OsStr, key: Key, workers: usize) -> Result<()> {
    let (kind, raw) = store::load(db, &key)?;
    ensure!(
        matches!(kind, DATA | FILE | FILE_INDEX),
        "expected file object"
    );
    let mut suffix = 0u64;
    let (temp, mut file) = loop {
        let temp = format!(".anvil-inplace-{suffix}.tmp");
        suffix += 1;
        // 临时文件不能与目标同名（含大小写不敏感文件系统）。
        if name.eq_ignore_ascii_case(OsStr::new(&temp)) {
            continue;
        }
        match dir.open_with(&temp, OpenOptions::new().write(true).create_new(true)) {
            Ok(f) => break (temp, f.into_std()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    let result = (|| -> Result<()> {
        write_file(db, &mut file, kind, &raw, 0, workers)?;
        file.sync_all()?;
        drop(file);
        dir.rename(&temp, dir, name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = dir.remove_file(&temp);
    }
    result
}

pub(crate) fn apply(
    db: &mut Connection,
    world: &Path,
    protection: Key,
    target: Key,
    fresh: bool,
    workers: usize,
    intent: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let tx = db.transaction()?;
    let before = manifest(&tx, protection)?;
    let after = manifest(&tx, target)?;
    let source = OfflineSource::new(world)?;
    check_names(&source, &before)?;
    intent()?; // 第一次文件系统改动之前持久化。之后任一步失败都保持停服。
    for (path, key) in before.iter().rev() {
        if after
            .get(path)
            .is_some_and(|v| v.is_some() == key.is_some())
        {
            continue;
        }
        let dir = source.directory(path.parent().context("missing parent")?)?;
        let name = path.file_name().context("missing name")?;
        if key.is_some() {
            dir.remove_file(name)?;
        } else {
            dir.remove_dir(name)?;
        }
    }
    for (path, key) in &after {
        if before.get(path) == Some(key) && (key.is_none() || fresh) {
            continue;
        }
        let dir = source.directory(path.parent().context("missing parent")?)?;
        let name = path.file_name().context("missing name")?;
        if let Some(key) = key {
            put_file(&tx, &dir, name, *key, workers).with_context(|| path.display().to_string())?;
        } else {
            dir.create_dir(name)?;
        }
        #[cfg(test)]
        crate::daemon::inplace_checkpoint();
    }
    check_names(&source, &after)?;
    ensure!(world.canonicalize()? == world, "world path replaced");
    sync_tree(world)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
#[test]
fn changes_types_prunes_extras_and_preserves_hard_link_peers() -> Result<()> {
    use crate::{backup, codec::Options};
    use std::fs;
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    store::init(&repo)?;
    let world = tmp.path().join("world");
    fs::create_dir_all(world.join("nested/empty"))?;
    fs::write(world.join("flat"), b"target")?;
    fs::write(world.join("same"), b"same")?;
    fs::write(world.join("hard"), b"target")?;
    let mut db = store::open(&repo)?;
    let cfg = Options::default();
    assert!(!cfg.rollback_in_place);
    assert!(Options::parse("rollback_mode=invalid").is_err());
    let target = backup::run(&mut db, &repo, &world, cfg)?;
    fs::remove_dir(world.join("nested/empty"))?;
    fs::remove_dir(world.join("nested"))?;
    fs::write(world.join("nested"), b"old")?;
    fs::remove_file(world.join("flat"))?;
    fs::create_dir(world.join("flat"))?;
    fs::write(world.join("flat/stale"), b"old")?;
    fs::write(world.join("hard"), b"before")?;
    fs::hard_link(world.join("hard"), tmp.path().join("peer"))?;
    let guard = backup::run(&mut db, &repo, &world, cfg)?;
    let world = world.canonicalize()?;
    let guard = store::snapshot(&db, guard)?;
    let target = store::snapshot(&db, target)?;
    apply(&mut db, &world, guard, target, true, 1, || Ok(()))?;
    assert_eq!(fs::read(tmp.path().join("peer"))?, b"before");
    assert_eq!(fs::read(world.join("hard"))?, b"target");
    assert_eq!(fs::read(world.join("flat"))?, b"target");
    assert!(world.join("nested/empty").is_dir());
    fs::write(world.join("same"), b"edit")?;
    apply(&mut db, &world, target, target, false, 1, || Ok(()))?;
    assert_eq!(fs::read(world.join("same"))?, b"same");
    Ok(())
}
