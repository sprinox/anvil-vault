//! 离线源必须静止。以目录句柄为锚逐级打开（每次只传一个文件名），不跟随链接。
use super::{RegionQueue, blocks, region_bytes, region_eligible, version};
use crate::{codec::Options, store::Key, tree};
use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use rusqlite::{Connection, params};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) struct Source {
    root: Dir,
    path: PathBuf,
}

fn open_dir(path: &Path) -> Result<Dir> {
    // 用户选定的根目录的父路径是信任边界；根本身也不能是重解析点。
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let dir = Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?;
        dir_token(&dir)?;
        Ok(dir)
    } else {
        Ok(Dir::open_ambient_dir(path, ambient_authority())?)
    }
}
fn dir_token(dir: &Dir) -> Result<Vec<u8>> {
    Ok(version::entry(&dir.try_clone()?.into_std_file(), true)?.token())
}
fn open_file(dir: &Dir, name: &std::ffi::OsStr) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsSyncExt;
        opts.nonblock(true);
    }
    Ok(dir.open_with(name, &opts)?.into_std())
}
impl Source {
    pub fn new(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        Ok(Self {
            root: open_dir(&path)?,
            path,
        })
    }
    pub(crate) fn directory(&self, rel: &Path) -> Result<Dir> {
        let mut dir = self.root.try_clone()?;
        for name in rel.iter() {
            dir = dir.open_dir_nofollow(name)?;
            dir_token(&dir)?;
        }
        Ok(dir)
    }
    // 在线扫描期间父目录也可能被换为链接。入库前从原世界句柄逐级复核文件身份。
    pub(super) fn file_version(&self, rel: &Path) -> Result<version::Version> {
        let dir = self.directory(rel.parent().context("missing parent")?)?;
        version::handle(&open_file(
            &dir,
            rel.file_name().context("missing file name")?,
        )?)
    }
    /// 以目录句柄逐级打开普通文件。源不可读或内容不同，交给仓库重建。
    pub(crate) fn matching_region(&self, rel: &Path, size: usize, key: &Key) -> Option<Vec<u8>> {
        if size > crate::region::MAX_REGION {
            return None;
        }
        let dir = self.directory(rel.parent()?).ok()?;
        let mut file = open_file(&dir, rel.file_name()?).ok()?;
        if version::handle(&file).ok()?.size != size as u64 {
            return None;
        }
        let mut raw = vec![0; size];
        file.read_exact(&mut raw).ok()?;
        (file.read(&mut [0]).ok()? == 0 && crate::store::digest(tree::DATA, &raw) == *key)
            .then_some(raw)
    }
    pub fn scan(&self, db: &Connection, root_depth: usize) -> Result<u64> {
        const INSERT: &str =
            "INSERT INTO scan(parent,name,rel,dir,size,version) VALUES(?,?,?,?,?,?)";
        let mut insert = db.prepare_cached(INSERT)?;
        let mut rel = PathBuf::new();
        let mut bytes = 0u64;
        let root_token = dir_token(&self.root)?;
        insert.execute(params![0, "", "", true, 0, root_token])?;
        // 显式 DFS 栈：即使 Windows 调试构建也能遍历格式允许的 128 层。
        let mut dirs = vec![(
            db.last_insert_rowid(),
            self.root.try_clone()?,
            self.root.entries()?,
            root_token,
        )];
        while let Some((id, dir, entries, token)) = dirs.last_mut() {
            let Some(entry) = entries.next().transpose()? else {
                ensure!(
                    dir_token(dir)? == *token,
                    "directory changed: {}",
                    rel.display()
                );
                dirs.pop();
                rel.pop();
                continue;
            };
            let name = entry.file_name();
            let name = name.to_str().context("non-UTF-8 filename")?;
            tree::valid_name(name)?;
            rel.push(name);
            let ty = entry.file_type()?;
            if ty.is_dir() {
                let child = dir.open_dir_nofollow(name)?;
                let token = dir_token(&child)?;
                insert.execute(params![*id, name, rel.to_str(), true, 0, token])?;
                tree::check_dir_depth(root_depth + dirs.len())?;
                let entries = child.entries()?;
                dirs.push((db.last_insert_rowid(), child, entries, token));
            } else {
                ensure!(ty.is_file(), "special file: {}", rel.display());
                let v = version::handle(&open_file(dir, name.as_ref())?)?;
                insert.execute(params![*id, name, rel.to_str(), false, v.size, v.token()])?;
                bytes = bytes.checked_add(v.size).context("source too large")?;
                rel.pop();
            }
        }
        Ok(bytes)
    }
    pub fn encode(
        &self,
        db: &Connection,
        rel: &str,
        size: u64,
        token: &[u8],
        pending: &mut RegionQueue<'_, '_>,
    ) -> Result<Key> {
        let path = Path::new(rel);
        let dir = self.directory(path.parent().context("missing file parent")?)?;
        let mut file = open_file(&dir, path.file_name().context("missing file name")?)?;
        ensure!(
            version::handle(&file)?.token() == token,
            "source replaced or changed since scan"
        );
        crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
        let cfg: Options = pending.cfg;
        let key = if region_eligible(path, size, cfg) {
            let mut raw = vec![0; size as usize];
            let timing = crate::metrics::time(&crate::metrics::SOURCE_READ_HASH_US);
            file.read_exact(&mut raw)?;
            ensure!(file.read(&mut [0])? == 0, "region grew during capture");
            drop(timing);
            region_bytes(db, raw, path, rel, pending)?
        } else {
            blocks(db, &mut file, path, rel, size, pending)?
        };
        ensure!(
            version::handle(&file)?.token() == token,
            "source changed during capture"
        );
        Ok(key)
    }
    pub fn validate(&self, db: &Connection) -> Result<()> {
        let mut dirs = db.prepare("SELECT id,rel,version FROM scan WHERE dir ORDER BY id DESC")?;
        let mut files = db.prepare("SELECT name,version FROM scan WHERE parent=? AND NOT dir")?;
        let mut rows = dirs.query([])?;
        while let Some(r) = rows.next()? {
            let rel = r.get_ref(1)?.as_str()?;
            let dir = self.directory(Path::new(rel))?;
            let mut children = files.query([r.get::<_, i64>(0)?])?;
            while let Some(child) = children.next()? {
                let name = child.get_ref(0)?.as_str()?;
                let f = open_file(&dir, name.as_ref())?;
                ensure!(
                    version::handle(&f)?.token() == child.get_ref(1)?.as_blob()?,
                    "file changed before publication: {}",
                    Path::new(rel).join(name).display()
                );
            }
            ensure!(
                dir_token(&dir)? == r.get_ref(2)?.as_blob()?,
                "directory changed before publication: {rel}"
            );
        }
        ensure!(
            dir_token(&open_dir(&self.path)?)? == dir_token(&self.root)?,
            "source root replaced"
        );
        Ok(())
    }
}
#[cfg(test)]
thread_local! { pub(super) static AFTER_SCAN: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backup, codec::Options, restore, store};
    #[test]
    fn capture_rejects_replaced_file_before_either_encoder_can_publish() -> Result<()> {
        fn substitute(root: &Path) {
            let file = std::fs::read_dir(root)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let old = root.with_file_name("old");
            let mtime = file.metadata().unwrap().modified().unwrap();
            std::fs::rename(&file, old).unwrap();
            std::fs::write(&file, vec![2; 16384]).unwrap();
            File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }
        for name in ["ordinary.bin", "damaged.mca"] {
            let tmp = tempfile::tempdir()?;
            let (repo, world) = (tmp.path().join("repo"), tmp.path().join("world"));
            std::fs::create_dir(&world)?;
            std::fs::write(world.join(name), vec![1; 16384])?;
            store::init(&repo)?;
            let mut db = store::open(&repo)?;
            let cfg = Options::default();
            backup::run(&mut db, &repo, &world, cfg)?;
            AFTER_SCAN.set(Some(substitute));
            let error = backup::run(&mut db, &repo, &world, cfg).unwrap_err();
            assert!(format!("{error:#}").contains("since scan"), "{error:#}");
            assert!(store::snapshot(&db, 2).is_err());
            let out = tmp.path().join("out");
            restore::run(&mut db, &repo, 1, &out)?;
            assert_eq!(std::fs::read(out.join(name))?, vec![1; 16384]);
        }
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn rejects_redirected_parent_and_nonregular_leaf() -> Result<()> {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir()?;
        let src = Source::new(t.path())?;
        std::fs::create_dir(t.path().join("sub"))?;
        symlink("sub", t.path().join("alias"))?;
        assert!(src.directory(Path::new("alias")).is_err());
        let f = t.path().join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&f)
                .status()?
                .success()
        );
        assert!(version::handle(&open_file(&src.root, "pipe".as_ref())?).is_err());
        symlink("pipe", t.path().join("leaf"))?;
        assert!(open_file(&src.root, "leaf".as_ref()).is_err());
        Ok(())
    }
}
