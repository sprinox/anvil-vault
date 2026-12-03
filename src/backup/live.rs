//! `save-all flush` 是启动信号，不是文件系统快照。先捕获、再入库；仅源变化可重试。
use super::{RegionQueue, blocks, region_bytes, region_eligible, version};
use crate::{
    codec::Options,
    store::{self, Key},
    tracking::Tracker,
};
use anyhow::{Context, Result, ensure};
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
    files: Cell<u64>,
    logical_bytes: Cell<u64>,
    capture: Cell<u64>,
    compare: Cell<u64>,
    final_read: Cell<u64>,
    spool_read: Cell<u64>,
    spool_write: Cell<u64>,
    retries: Cell<u64>,
    discarded: Cell<u64>,
}
impl LiveIo {
    fn included(&self, size: u64) {
        self.files.set(self.files.get() + 1);
        self.logical_bytes.set(self.logical_bytes.get() + size);
    }
    pub(crate) fn totals(&self) -> (u64, u64) {
        (self.files.get(), self.logical_bytes.get())
    }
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

#[derive(Debug)]
pub(super) struct SourceIssue;
impl std::fmt::Display for SourceIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source read failed")
    }
}
#[derive(Default)]
pub(super) struct Warnings {
    count: usize,
    examples: Vec<String>,
}
impl Warnings {
    pub fn add(&mut self, path: &Path, reason: impl std::fmt::Display) {
        self.count += 1;
        let item = format!("{} — {reason}", path.display());
        eprintln!("live backup warning: {item}");
        if self.examples.len() < 8 {
            self.examples.push(item);
        }
    }
    pub fn message(&self) -> Option<String> {
        (self.count > 0).then(|| {
            format!(
                "在线快照有 {} 项告警（最多列出 8 项）：{}",
                self.count,
                self.examples.join("；")
            )
        })
    }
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
            let n = (&mut src)
                .take(size)
                .read_to_end(&mut raw)
                .context(SourceIssue)? as u64;
            (Self::Memory(raw), n)
        } else {
            let mut tmp =
                tempfile::tempfile_in(repo).context("creating live backup scratch file")?;
            let mut n = 0;
            let mut buf = [0u8; 64 << 10];
            let mut limited = (&mut src).take(size);
            let mut out = Count(&mut tmp, &io.spool_write);
            loop {
                let len = limited.read(&mut buf).context(SourceIssue)?;
                if len == 0 {
                    break;
                }
                out.write_all(&buf[..len])?;
                n += len as u64;
            }
            tmp.rewind()?;
            (Self::Spool(tmp), n)
        };
        Ok((n == size && src.read(&mut [0]).context(SourceIssue)? == 0).then_some(image))
    }
    fn confirm(&mut self, src: &mut File, io: &LiveIo) -> Result<Option<Key>> {
        src.rewind().context(SourceIssue)?;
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
                return Err(e).context(SourceIssue);
            }
            hash.update(&a[..n]);
            if a[..n] != b[..n] {
                return Ok(None);
            }
        }
        if let Self::Spool(f) = self {
            f.rewind()?;
        }
        Ok((src.read(&mut [0]).context(SourceIssue)? == 0).then(|| *hash.finalize().as_bytes()))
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
            Self::Memory(raw) => blocks(db, raw.as_slice(), path, rel, size, jobs),
            Self::Spool(f) => blocks(db, Count(f, &reader.io.spool_read), path, rel, size, jobs),
        }
    }
}

pub(super) struct Reader<'a> {
    pub io: &'a LiveIo,
    pub db: &'a Connection,
    pub repo: &'a Path,
    pub cfg: Options,
    pub policy: Policy,
    pub source: super::OfflineSource,
    pub warnings: std::cell::RefCell<&'a mut Warnings>,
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
                    let (f, shared) =
                        version::open(path, independent || stats).context(SourceIssue)?;
                    (f, None, shared)
                }
            };
            let before = version::handle(&src).context(SourceIssue)?;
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
                self.io.included(size);
                return Ok((
                    key,
                    Witness {
                        version: before.token(),
                        content: None,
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
                Some(digest)
            } else {
                None
            };
            let after = version::handle(&src).context(SourceIssue)?;
            drop(capture);
            drop(src); // NTFS probe 可能独占，先释放再按路径查 ID，识别 rename 替换。
            if before != after
                || after
                    != self
                        .source
                        .file_version(Path::new(rel))
                        .context(SourceIssue)?
            {
                continue;
            }
            let key = image.encode(self, path, rel, jobs, size)?;
            if let Some(t) = tracker.as_deref_mut() {
                t.remember(rel.into(), proof, key, region);
            }
            self.io.included(size);
            return Ok((
                key,
                Witness {
                    version: after.token(),
                    content,
                },
            ));
        }
        Err(anyhow::anyhow!(
            "unstable across {ATTEMPTS} capture attempts"
        ))
        .context(SourceIssue)
    }
}
pub(super) fn validate(
    db: &Connection,
    root: &Path,
    io: &LiveIo,
    warnings: &mut Warnings,
) -> Result<()> {
    #[cfg(test)]
    test_hook(Point::BeforePublish, root);
    let mut stmt =
        db.prepare("SELECT rel,dir,mtime,version,content,id FROM scan ORDER BY id DESC")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let rel = row.get_ref(0)?.as_str()?;
        let path = root.join(rel);
        let same = if row.get::<_, bool>(1)? {
            let mtime = row.get::<_, i64>(2)?;
            let id = row.get(5)?;
            (|| -> Result<bool> {
                let m = super::metadata(&path).context(SourceIssue)?;
                Ok(m.is_dir()
                    && super::stamp(&m).context(SourceIssue)? == mtime
                    && members_match(db, &path, id, rel.is_empty())?)
            })()
        } else {
            let token = row.get_ref(3)?.as_blob()?;
            let digest = row.get(4)?;
            confirm_file(&path, token, digest, io).context(SourceIssue)
        };
        match same {
            Ok(true) => (),
            Ok(false) => warnings.add(&path, "提交前源已变化，保留捕获结果"),
            Err(e) if e.is::<SourceIssue>() => {
                warnings.add(&path, format!("提交前无法复核，保留捕获结果（{e:#}）"))
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// 目录时间戳可能延迟更新或被恢复。按名字核对，复用临时索引，内存与目录宽度无关。
fn members_match(db: &Connection, path: &Path, id: i64, root: bool) -> Result<bool> {
    let expected: usize = db
        .prepare_cached("SELECT count(*) FROM scan WHERE parent=?")?
        .query_row([id], |r| r.get(0))?;
    let mut find = db.prepare_cached("SELECT 1 FROM scan WHERE parent=? AND name=?")?;
    let mut found = 0;
    for entry in fs::read_dir(path).context(SourceIssue)? {
        let name = entry.context(SourceIssue)?.file_name();
        if root && name == "session.lock" {
            continue;
        }
        if !find.exists(rusqlite::params![id, name.to_str().context(SourceIssue)?])? {
            return Ok(false);
        }
        found += 1;
    }
    Ok(found == expected)
}

// 已有写句柄可能推迟 Windows 时间戳更新：只对这些普通文件复读，而非重哈希整棵树。
fn confirm_file(path: &Path, token: &[u8], digest: Option<Key>, io: &LiveIo) -> Result<bool> {
    #[cfg(not(windows))]
    if digest.is_none() {
        return Ok(version::named(path)?.token() == token);
    }
    let (mut f, writer) = version::open(path, false)?;
    let v = version::handle(&f)?;
    if v.token() != token {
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
    Ok(n == size
        && src.read(&mut [0]).context(SourceIssue)? == 0
        && hash.finalize().as_bytes() == &digest)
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
