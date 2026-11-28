//! `save-all flush` 是启动信号，不是文件系统快照。先捕获、再入库；仅源变化可重试。
use super::{RegionQueue, blocks, region_bytes, region_eligible, version};
use crate::{
    codec::Options,
    store::{self, Key},
    tracking::Tracker,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};

const ATTEMPTS: usize = 3;
const RAM_LIMIT: u64 = 4 << 20;
const POLICY: &str = "live-independent-files.txt";

#[derive(Default)]
pub(super) struct Policy(HashSet<PathBuf>);
impl Policy {
    pub fn load(repo: &Path) -> Result<Self> {
        let text = match fs::read_to_string(repo.join(POLICY)) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context(POLICY),
        };
        let mut paths = HashSet::new();
        for (i, s) in text.lines().enumerate() {
            let s = s.trim();
            if s.is_empty() || s.starts_with('#') {
                continue;
            }
            for part in s.split('/') {
                crate::tree::valid_name(part).with_context(|| {
                    format!("{POLICY}:{}: expected an exact relative file path", i + 1)
                })?;
            }
            paths.insert(s.split('/').collect());
        }
        Ok(Self(paths))
    }
    pub fn independent(&self, rel: &str) -> bool {
        self.0.contains(Path::new(rel))
    }
}

enum Image {
    Memory(Vec<u8>),
    Spool(File),
}
impl Image {
    fn capture(src: &mut File, repo: &Path, size: u64, region: bool) -> Result<Option<Self>> {
        // MCA 编码本来就需要这份缓冲；其余大文件只在仓库卷暂存当前一份，不碰世界目录。
        let (image, n) = if region || size <= RAM_LIMIT {
            let mut raw = Vec::with_capacity(size as usize);
            let n = src.take(size).read_to_end(&mut raw)? as u64;
            (Self::Memory(raw), n)
        } else {
            let mut tmp =
                tempfile::tempfile_in(repo).context("creating live backup scratch file")?;
            let n = io::copy(&mut src.take(size), &mut tmp)?;
            tmp.rewind()?;
            (Self::Spool(tmp), n)
        };
        Ok((n == size && src.read(&mut [0])? == 0).then_some(image))
    }
    fn confirm(&mut self, src: &mut File) -> Result<Option<Key>> {
        src.rewind()?;
        let mut memory;
        let scratch: &mut dyn Read = match self {
            Self::Memory(raw) => {
                memory = raw.as_slice();
                &mut memory
            }
            Self::Spool(f) => f,
        };
        let mut a = [0u8; 32 << 10];
        let mut b = [0u8; 32 << 10];
        let mut hash = blake3::Hasher::new();
        loop {
            let n = scratch.read(&mut a)?;
            if n == 0 {
                break;
            }
            if let Err(e) = src.read_exact(&mut b[..n]) {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(e.into());
            }
            hash.update(&a[..n]);
            if a[..n] != b[..n] {
                return Ok(None);
            }
        }
        if let Self::Spool(f) = self {
            f.rewind()?;
        }
        Ok((src.read(&mut [0])? == 0).then(|| *hash.finalize().as_bytes()))
    }
    fn encode(
        self,
        db: &Connection,
        path: &Path,
        rel: &str,
        cfg: Options,
        jobs: &mut RegionQueue<'_, '_>,
        size: u64,
    ) -> Result<Key> {
        match self {
            Self::Memory(raw) if region_eligible(path, size, cfg) => {
                region_bytes(db, raw, path, rel, jobs)
            }
            Self::Memory(raw) => blocks(db, raw.as_slice(), path, rel, size, jobs.block_options()),
            Self::Spool(f) => blocks(db, f, path, rel, size, jobs.block_options()),
        }
    }
}

pub(super) struct Reader<'a> {
    pub db: &'a Connection,
    pub repo: &'a Path,
    pub cfg: Options,
    pub policy: Policy,
}
pub(super) struct Witness {
    pub version: Vec<u8>,
    pub content: Option<Key>,
}
impl Reader<'_> {
    pub fn file(
        &self,
        path: &Path,
        rel: &str,
        mut tracker: Option<&mut Tracker>,
        jobs: &mut RegionQueue<'_, '_>,
    ) -> Result<(Key, Witness)> {
        let independent = self.policy.independent(rel);
        for _ in 0..ATTEMPTS {
            // 重试必须重新打开路径、取当前长度，不沿用目录扫描时的过期 size/mtime。
            let probed = tracker
                .as_deref()
                .filter(|_| !independent)
                .and_then(|t| t.probe(path));
            let (mut src, proof, shared_writer) = match probed {
                Some((f, rev)) => (f, Some(rev), false),
                None => {
                    let (f, shared) = version::open(path, independent)?;
                    (f, None, shared)
                }
            };
            let before = version::handle(&src)?;
            // Unix probe 和获取版本之间可能发生写入。严禁把旧缓存 key 绑定到新版本。
            if proof.is_some_and(|rev| !rev.matches_handle(&src)) {
                continue;
            }
            let size = before.size;
            let region = region_eligible(path, size, self.cfg);
            if let Some(t) = tracker.as_deref_mut()
                && let Some(key) = t.hit(rel, proof, size, region)
            {
                ensure!(store::exists(self.db, &key)?, "tracked object missing");
                return Ok((
                    key,
                    Witness {
                        version: before.token(false),
                        content: None,
                    },
                ));
            }
            crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
            let capture = crate::metrics::time(&crate::metrics::LIVE_CAPTURE_US);
            let Some(mut image) = Image::capture(&mut src, self.repo, size, region)? else {
                continue;
            };
            #[cfg(test)]
            test_hook(Point::Copied, path);
            let content = if independent || shared_writer {
                crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
                let Some(digest) = image.confirm(&mut src)? else {
                    continue;
                };
                (!independent).then_some(digest)
            } else {
                None
            };
            let after = version::handle(&src)?;
            drop(capture);
            drop(src); // NTFS probe 可能独占，先释放再按路径查 ID，识别 rename 替换。
            if before != after || after != version::named(path)? {
                continue;
            }
            let key = image.encode(self.db, path, rel, self.cfg, jobs, size)?;
            if let Some(t) = tracker.as_deref_mut() {
                t.remember(rel.into(), proof, key, region);
            }
            return Ok((
                key,
                Witness {
                    version: after.token(independent),
                    content,
                },
            ));
        }
        bail!(
            "source kept changing across {ATTEMPTS} capture attempts: {rel}; quiesce the writer or back up offline"
        )
    }
}
impl Policy {
    pub fn validate(&self, db: &Connection, root: &Path) -> Result<()> {
        #[cfg(test)]
        test_hook(Point::BeforePublish, root);
        let mut stmt =
            db.prepare("SELECT rel,dir,mtime,version,content,id FROM scan ORDER BY id DESC")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let rel = r.get_ref(0)?.as_str()?;
            let path = root.join(rel);
            let same = if r.get::<_, bool>(1)? {
                let m = super::metadata(&path).with_context(|| path.display().to_string())?;
                m.is_dir()
                    && super::stamp(&m)? == r.get::<_, i64>(2)?
                    && members_match(db, &path, r.get(5)?, rel.is_empty())
                        .with_context(|| path.display().to_string())?
            } else {
                let token = r.get_ref(3)?.as_blob()?;
                let independent = self.independent(rel);
                let check = || -> Result<bool> {
                    #[cfg(windows)]
                    if !independent {
                        return confirm_windows(&path, token, r.get(4)?);
                    }
                    Ok(version::named(&path)?.token(independent) == token)
                };
                check().with_context(|| path.display().to_string())?
            };
            ensure!(
                same,
                "source changed before publication: {}; quiesce the writer or back up offline",
                path.display()
            );
        }
        Ok(())
    }
}

// 目录时间戳可能延迟更新或被恢复。按名字核对，复用临时索引，内存与目录宽度无关。
fn members_match(db: &Connection, path: &Path, id: i64, root: bool) -> Result<bool> {
    let expected: usize = db
        .prepare_cached("SELECT count(*) FROM scan WHERE parent=?")?
        .query_row([id], |r| r.get(0))?;
    let mut find = db.prepare_cached("SELECT 1 FROM scan WHERE parent=? AND name=?")?;
    let mut found = 0;
    for entry in fs::read_dir(path)? {
        let name = entry?.file_name();
        if root && name == "session.lock" {
            continue;
        }
        if !find.exists(rusqlite::params![
            id,
            name.to_str().context("non-UTF-8 path")?
        ])? {
            return Ok(false);
        }
        found += 1;
    }
    Ok(found == expected)
}

// 已有写句柄可能推迟 Windows 时间戳更新：只对这些普通文件复读，而非重哈希整棵树。
#[cfg(windows)]
fn confirm_windows(path: &Path, token: &[u8], digest: Option<Key>) -> Result<bool> {
    let (mut f, writer) = version::open(path, false)?;
    let v = version::handle(&f)?;
    if v.token(false) != token {
        return Ok(false);
    }
    let Some(digest) = digest else {
        return Ok(!writer);
    };
    let mut hash = blake3::Hasher::new();
    crate::metrics::add(&crate::metrics::SOURCE_BYTES, v.size);
    let n = io::copy(&mut (&mut f).take(v.size), &mut hash)?;
    Ok(n == v.size
        && f.read(&mut [0])? == 0
        && hash.finalize().as_bytes() == &digest
        && v == version::handle(&f)?)
}

#[cfg(test)]
#[derive(PartialEq, Eq)]
enum Point {
    Copied,
    BeforePublish,
}
#[cfg(test)]
type TestHook = fn(Point, &Path);
#[cfg(test)]
thread_local! { static HOOK: std::cell::Cell<Option<TestHook>> = const { std::cell::Cell::new(None) }; }
#[cfg(test)]
fn test_hook(p: Point, path: &Path) {
    if let Some(h) = HOOK.get() {
        h(p, path);
    }
}

#[cfg(test)]
mod tests;
