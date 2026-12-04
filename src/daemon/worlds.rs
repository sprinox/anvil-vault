//! 同一组世界共享一次快照发布、保护备份和切换意图。
use super::{restore, setting, store};
use crate::{backup, tree};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

pub(super) fn arguments(args: &[&str]) -> Result<(PathBuf, Vec<PathBuf>, bool)> {
    let (world, mut rest) = args.split_first().context("expected WORLD")?;
    let mut extras = Vec::new();
    let mut rollback = None;
    while let Some((flag, tail)) = rest.split_first() {
        rest = tail;
        match *flag {
            "--world" => {
                let (path, tail) = rest.split_first().context("--world needs a directory")?;
                extras.push(PathBuf::from(path));
                rest = tail;
            }
            "--allow-rollback" | "--no-rollback" if rollback.is_none() => {
                rollback = Some(*flag == "--allow-rollback")
            }
            _ => bail!("unexpected start option {flag}"),
        }
    }
    Ok((PathBuf::from(world), extras, rollback.unwrap_or(true)))
}

pub(super) fn bound_extras(q: &Connection) -> Result<Vec<PathBuf>> {
    let json: Option<String> = q
        .query_row("SELECT v FROM settings WHERE k='extra_worlds'", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(serde_json::from_str(json.as_deref().unwrap_or("[]"))?)
}

pub(crate) fn validate(
    repo: &Path,
    world: PathBuf,
    extras: Vec<PathBuf>,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    let repo = repo.canonicalize()?;
    let mut paths = Vec::<PathBuf>::new();
    let mut names = HashSet::new();
    for path in std::iter::once(world).chain(extras) {
        ensure!(
            backup::metadata(&path)?.is_dir(),
            "world is not a directory: {}",
            path.display()
        );
        let path = path.canonicalize()?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid world name")?;
        tree::valid_name(name)?;
        ensure!(
            names.insert(name.to_lowercase()),
            "duplicate world name: {name}"
        );
        ensure!(
            !repo.starts_with(&path)
                && !path.starts_with(&repo)
                && paths
                    .iter()
                    .all(|p| !p.starts_with(&path) && !path.starts_with(p)),
            "overlapping world or repository paths"
        );
        paths.push(path);
    }
    let world = paths.remove(0);
    paths.sort();
    Ok((world, paths))
}

pub(super) fn bind(
    q: &mut Connection,
    repo: &Path,
    world: PathBuf,
    extras: Vec<PathBuf>,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    let (world, paths) = validate(repo, world, extras)?;
    let tx = q.transaction()?;
    let previous: Option<String> = tx
        .query_row("SELECT v FROM settings WHERE k='world'", [], |r| r.get(0))
        .optional()?;
    if previous.is_some() {
        ensure!(
            Path::new(&setting(&tx, "world")?) == world && bound_extras(&tx)? == paths,
            "queue bound to a different world set"
        );
    } else {
        tx.execute(
            "INSERT INTO settings VALUES('world',?)",
            [world.to_str().context("non-UTF8 world")?],
        )?;
        tx.execute(
            "INSERT INTO settings VALUES('extra_worlds',?)",
            [serde_json::to_string(&paths)?],
        )?;
    }
    tx.commit()?;
    Ok((world, paths))
}

pub(super) fn roots(
    db: &Connection,
    snapshot: i64,
    worlds: &[&PathBuf],
) -> Result<Vec<store::Key>> {
    let root = store::snapshot(db, snapshot)?;
    if worlds.len() == 1 {
        return Ok(vec![root]);
    }
    // 只解根目录及其分页。匹配全套目录名后才允许切换。
    let mut found = BTreeMap::new();
    let mut pages = vec![(root, 0)];
    while let Some((key, depth)) = pages.pop() {
        let (kind, raw) = store::load(db, &key)?;
        ensure!(
            depth < 20 && matches!(kind, tree::DIR | tree::DIR_INDEX),
            "invalid multi-world snapshot root"
        );
        tree::children(&raw, kind, |name, key| {
            if let Some(name) = name {
                let child: u8 =
                    db.query_one("SELECT kind FROM objects WHERE key=?", [key], |r| r.get(0))?;
                ensure!(
                    matches!(child, tree::DIR | tree::DIR_INDEX)
                        && found.insert(name.to_owned(), key).is_none(),
                    "unexpected snapshot member {name}"
                );
            } else {
                pages.push((key, depth + 1));
            }
            Ok(())
        })?;
    }
    ensure!(
        found.len() == worlds.len(),
        "snapshot world set differs from configured worlds"
    );
    worlds
        .iter()
        .map(|w| {
            found
                .remove(
                    w.file_name()
                        .and_then(|s| s.to_str())
                        .context("invalid world name")?,
                )
                .context("missing configured world in snapshot")
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn switch(
    db: &mut Connection,
    repo: &Path,
    worlds: &[&PathBuf],
    targets: &[store::Key],
    guards: &[store::Key],
    tag: &str,
    fresh: bool,
    in_place: bool,
    intent: impl Fn() -> Result<()>,
) -> Result<()> {
    let workers = crate::resources::WorkerBudget::restore_workers(repo);
    let mut staged = Vec::new();
    for (i, world) in worlds.iter().copied().enumerate() {
        ensure!(world.canonicalize()? == *world, "world path replaced");
        if in_place {
            restore::inplace::apply(db, world, guards[i], targets[i], fresh, workers, || {
                if i == 0 { intent() } else { Ok(()) }
            })?;
        } else {
            let suffix = if i == 0 {
                tag.to_owned()
            } else {
                format!("{tag}.world-{i}")
            };
            let stage = world.with_file_name(format!(".anvil-stage-{suffix}"));
            let old = world.with_file_name(format!(".anvil-old-{suffix}"));
            backup::absent(&old)?;
            let source = if fresh {
                backup::OfflineSource::new(world).ok()
            } else {
                None
            };
            let prefix = if worlds.len() > 1 {
                format!(
                    "{}{}",
                    world
                        .file_name()
                        .and_then(|s| s.to_str())
                        .context("invalid world name")?,
                    std::path::MAIN_SEPARATOR
                )
            } else {
                String::new()
            };
            restore::restore_root(
                db,
                repo,
                targets[i],
                &stage,
                true,
                source.as_ref().map(|src| (src, prefix.as_str())),
            )?;
            staged.push((world, stage, old));
        }
    }
    if !in_place {
        intent()?;
        for (world, stage, old) in staged {
            ensure!(
                world.canonicalize()? == *world && stage.canonicalize()? == stage,
                "world or staged directory replaced"
            );
            let parent = world.parent().context("world parent")?;
            restore::rename_new(world, &old)?;
            restore::sync_directory(parent)?;
            #[cfg(test)]
            super::tests::checkpoint("between-renames");
            restore::rename_new(&stage, world)?;
            restore::sync_directory(parent)?;
            #[cfg(test)]
            super::tests::checkpoint("after-world-switch");
        }
    }
    Ok(())
}
