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
    cell::Cell,
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

const ATTEMPTS: usize = 3;
const RAM_LIMIT: u64 = 4 << 20;
const POLICY: &str = "live-independent-files.txt";

#[derive(Default)]
pub(crate) struct LiveIo {
    capture: Cell<u64>,
    compare: Cell<u64>,
    final_read: Cell<u64>,
    spool_read: Cell<u64>,
    spool_write: Cell<u64>,
    retries: Cell<u64>,
    discarded: Cell<u64>,
}
impl std::fmt::Display for LiveIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "capture_bytes={} compare_bytes={} final_read_bytes={} spool_read_bytes={} spool_write_bytes={} capture_retries={} retried_source_bytes={}",
            self.capture.get(),
            self.compare.get(),
            self.final_read.get(),
            self.spool_read.get(),
            self.spool_write.get(),
            self.retries.get(),
            self.discarded.get()
        )
    }
}
// 只统计 read/write 实际返回的字节（含短读和 EOF 探针），不把页缓存命中算成设备 I/O。
struct Count<'a, T>(T, &'a Cell<u64>);
impl<T: Read> Read for Count<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.set(self.1.get() + n as u64);
        Ok(n)
    }
}
impl<T: Write> Write for Count<'_, T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.0.write(buf)?;
        self.1.set(self.1.get() + n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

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

// 仅匹配世界根下的两个原版布局，不能误匹配其他目录或名称相似的模组文件。
fn player_stats(rel: &str) -> bool {
    let p = Path::new(rel);
    if !matches!(p.parent(), Some(d) if d == Path::new("stats") || d == Path::new("players/stats"))
    {
        return false;
    }
    let Some(uuid) = p
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix(".json"))
    else {
        return false;
    };
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

enum Image {
    Memory(Vec<u8>),
    Spool(File),
}
impl Image {
    fn capture(
        src: &mut File,
        repo: &Path,
        size: u64,
        region: bool,
        io: &LiveIo,
    ) -> Result<Option<Self>> {
        let mut src = Count(src, &io.capture);
        // MCA 编码本来就需要这份缓冲；其余大文件只在仓库卷暂存当前一份，不碰世界目录。
        let (image, n) = if region || size <= RAM_LIMIT {
            let mut raw = Vec::with_capacity(size as usize);
            let n = (&mut src).take(size).read_to_end(&mut raw)? as u64;
            (Self::Memory(raw), n)
        } else {
            let mut tmp =
                tempfile::tempfile_in(repo).context("creating live backup scratch file")?;
            let n = io::copy(
                &mut (&mut src).take(size),
                &mut Count(&mut tmp, &io.spool_write),
            )?;
            tmp.rewind()?;
            (Self::Spool(tmp), n)
        };
        Ok((n == size && src.read(&mut [0])? == 0).then_some(image))
    }
    fn confirm(&mut self, src: &mut File, io: &LiveIo) -> Result<Option<Key>> {
        src.rewind()?;
        let mut src = Count(src, &io.compare);
        let mut memory;
        let mut spool;
        let scratch: &mut dyn Read = match self {
            Self::Memory(raw) => {
                memory = raw.as_slice();
                &mut memory
            }
            Self::Spool(f) => {
                spool = Count(f, &io.spool_read);
                &mut spool
            }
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
        reader: &Reader<'_>,
        path: &Path,
        rel: &str,
        jobs: &mut RegionQueue<'_, '_>,
        size: u64,
    ) -> Result<Key> {
        let db = reader.db;
        match self {
            Self::Memory(raw) if region_eligible(path, size, reader.cfg) => {
                region_bytes(db, raw, path, rel, jobs)
            }
            Self::Memory(raw) => blocks(db, raw.as_slice(), path, rel, size, jobs.block_options()),
            Self::Spool(f) => blocks(
                db,
                Count(f, &reader.io.spool_read),
                path,
                rel,
                size,
                jobs.block_options(),
            ),
        }
    }
}

pub(super) struct Reader<'a> {
    pub io: &'a LiveIo,
    pub db: &'a Connection,
    pub repo: &'a Path,
    pub cfg: Options,
    pub policy: Policy,
}
pub(super) struct Witness {
    pub version: Vec<u8>,
    pub content: Option<Key>,
    pub stable_stats: bool,
}
impl Reader<'_> {
    pub fn file(
        &self,
        path: &Path,
        rel: &str,
        mut tracker: Option<&mut Tracker>,
        jobs: &mut RegionQueue<'_, '_>,
    ) -> Result<(Key, Witness)> {
        let stats = player_stats(rel);
        let independent = !stats && self.policy.independent(rel);
        let source_bytes = || self.io.capture.get() + self.io.compare.get();
        let mut start = source_bytes();
        for attempt in 0..ATTEMPTS {
            if attempt != 0 {
                self.io.retries.set(self.io.retries.get() + 1);
                self.io
                    .discarded
                    .set(self.io.discarded.get() + source_bytes() - start);
                start = source_bytes();
            }
            // 重试必须重新打开路径、取当前长度，不沿用目录扫描时的过期 size/mtime。
            let probed = tracker
                .as_deref()
                .filter(|_| !independent && !stats)
                .and_then(|t| t.probe(path));
            let (mut src, proof, shared_writer) = match probed {
                Some((f, rev)) => (f, Some(rev), false),
                None => {
                    let (f, shared) = version::open(path, independent || stats)?;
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
                        stable_stats: false,
                    },
                ));
            }
            crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
            let capture = crate::metrics::time(&crate::metrics::LIVE_CAPTURE_US);
            let Some(mut image) = Image::capture(&mut src, self.repo, size, region, self.io)?
            else {
                continue;
            };
            #[cfg(test)]
            test_hook(Point::Copied, path);
            let content = if stats || independent || shared_writer {
                crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
                let Some(digest) = image.confirm(&mut src, self.io)? else {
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
            // 大文件、损坏的统计 JSON 仍按普通文件备份，只有完整 JSON 对象可接受捕获后的变化。
            let stable_stats = stats
                && matches!(&image, Image::Memory(bytes) if
                matches!(serde_json::from_slice::<serde_json::Value>(bytes), Ok(serde_json::Value::Object(_))));
            let key = image.encode(self, path, rel, jobs, size)?;
            if let Some(t) = tracker.as_deref_mut() {
                t.remember(rel.into(), proof, key, region);
            }
            return Ok((
                key,
                Witness {
                    stable_stats,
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
    pub fn validate(&self, db: &Connection, root: &Path, io: &LiveIo) -> Result<Option<String>> {
        #[cfg(test)]
        test_hook(Point::BeforePublish, root);
        let mut stmt = db.prepare(
            "SELECT rel,dir,mtime,version,content,id,stable_stats FROM scan ORDER BY id DESC",
        )?;
        let mut rows = stmt.query([])?;
        let mut changed = 0usize;
        let mut example = String::new();
        while let Some(r) = rows.next()? {
            let rel = r.get_ref(0)?.as_str()?;
            let path = root.join(rel);
            let same = if r.get::<_, bool>(1)? {
                let m = super::metadata(&path).with_context(|| path.display().to_string())?;
                m.is_dir()
                    && super::stamp(&m)? == r.get::<_, i64>(2)?
                    && members_match(db, &path, r.get(5)?, rel.is_empty())
                        .with_context(|| path.display().to_string())?
            } else if r.get::<_, bool>(6)? {
                let token = r.get_ref(3)?.as_blob()?;
                let (mut file, _) = version::open(&path, true).with_context(|| rel.to_owned())?;
                let current = version::handle(&file)?;
                let same_file = current.matches_identity(token);
                if same_file
                    && (current.token(false) != token
                        || !content_matches(&mut file, current.size, r.get(4)?, io)?)
                {
                    if changed == 0 {
                        example = rel.to_owned();
                    }
                    changed += 1;
                }
                same_file && version::named(&path)?.matches_identity(token)
            } else {
                let token = r.get_ref(3)?.as_blob()?;
                let independent = !player_stats(rel) && self.independent(rel);
                let check = || -> Result<bool> {
                    #[cfg(windows)]
                    if !independent {
                        return confirm_windows(&path, token, r.get(4)?, io);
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
        Ok((changed > 0).then(|| {
            format!("{changed} 个玩家统计文件在捕获后变化，快照保留捕获时的统计值（{example}）")
        }))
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
fn confirm_windows(path: &Path, token: &[u8], digest: Option<Key>, io: &LiveIo) -> Result<bool> {
    let (mut f, writer) = version::open(path, false)?;
    let v = version::handle(&f)?;
    if v.token(false) != token {
        return Ok(false);
    }
    let Some(digest) = digest else {
        return Ok(!writer);
    };
    Ok(content_matches(&mut f, v.size, digest, io)? && v == version::handle(&f)?)
}

fn content_matches(f: &mut File, size: u64, digest: Key, io: &LiveIo) -> Result<bool> {
    let mut hash = blake3::Hasher::new();
    crate::metrics::add(&crate::metrics::SOURCE_BYTES, size);
    let mut src = Count(f, &io.final_read);
    let n = io::copy(&mut (&mut src).take(size), &mut hash)?;
    Ok(n == size && src.read(&mut [0])? == 0 && hash.finalize().as_bytes() == &digest)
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
