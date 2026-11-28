//! Binary Merkle pages. A file or a directory takes O(log(fanout)) builder pages in RAM.
use crate::{
    codec::Options,
    store::{self, Key},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;

pub const DATA: u8 = 0;
pub const FILE: u8 = 1;
pub const FILE_INDEX: u8 = 2;
pub const DIR: u8 = 3;
pub const DIR_INDEX: u8 = 4;
const FANOUT: usize = 128;
// 快照根为第 0 层；仅具名子目录增加深度，文件名和分页索引均不占一层。
pub const MAX_DIR_DEPTH: usize = 128;
pub fn check_dir_depth(depth: usize) -> Result<()> {
    ensure!(
        depth <= MAX_DIR_DEPTH,
        "directory nesting {depth} exceeds {MAX_DIR_DEPTH}"
    );
    Ok(())
}
pub fn valid_name(name: &str) -> Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(p).is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    ensure!(
        !name.is_empty()
            && name.len() <= 1024
            && !device
            && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control),
        "unsupported filename {name:?}"
    );
    Ok(())
}

pub fn children(
    mut bytes: &[u8],
    kind: u8,
    mut visit: impl FnMut(Option<&str>, Key) -> Result<()>,
) -> Result<()> {
    ensure!((FILE..=DIR_INDEX).contains(&kind), "bad page kind");
    let mut n = 0;
    while !bytes.is_empty() {
        n += 1;
        ensure!(n <= FANOUT, "overfull page");
        let name = if kind == DIR {
            let len = u16::from_le_bytes(bytes.split_off(..2).context("short entry")?.try_into()?)
                as usize;
            let name = std::str::from_utf8(bytes.split_off(..len).context("short name")?)?;
            valid_name(name)?;
            Some(name)
        } else {
            None
        };
        let key = bytes
            .split_off(..32)
            .context("short object key")?
            .try_into()?;
        visit(name, key)?;
    }
    Ok(())
}
pub fn legal_edge(parent: u8, child: u8) -> bool {
    match parent {
        FILE => child == DATA,
        FILE_INDEX => matches!(child, FILE | FILE_INDEX),
        DIR => matches!(child, DATA | FILE | FILE_INDEX | DIR | DIR_INDEX),
        DIR_INDEX => matches!(child, DIR | DIR_INDEX),
        _ => false,
    }
}
#[derive(Default)]
struct Page {
    bytes: Vec<u8>,
    count: usize,
}
pub struct Builder {
    leaf: u8,
    cfg: Options,
    levels: Vec<Page>,
}
impl Builder {
    pub fn new(leaf: u8, cfg: Options) -> Self {
        Self {
            leaf,
            cfg,
            levels: vec![Page::default()],
        }
    }
    fn flush(&mut self, db: &Connection, level: usize) -> Result<Key> {
        let page = std::mem::take(&mut self.levels[level]);
        store::put_page(db, self.leaf + u8::from(level > 0), &page.bytes, self.cfg)
    }
    fn append(
        &mut self,
        db: &Connection,
        mut level: usize,
        name: Option<&str>,
        mut key: Key,
    ) -> Result<()> {
        loop {
            if self.levels.len() == level {
                self.levels.push(Page::default());
            }
            let p = &mut self.levels[level];
            if level == 0
                && let Some(s) = name
            {
                p.bytes.extend_from_slice(&(s.len() as u16).to_le_bytes());
                p.bytes.extend_from_slice(s.as_bytes());
            }
            p.bytes.extend_from_slice(&key);
            p.count += 1;
            if p.count < FANOUT {
                return Ok(());
            }
            key = self.flush(db, level)?;
            level += 1;
        }
    }
    pub fn push(&mut self, db: &Connection, name: Option<&str>, key: Key) -> Result<()> {
        self.append(db, 0, name, key)
    }
    pub fn finish(mut self, db: &Connection) -> Result<Key> {
        let mut level = 0;
        loop {
            let last = level + 1 == self.levels.len();
            let p = &self.levels[level];
            if last && level > 0 && p.count == 1 {
                return Ok(p.bytes.as_slice().try_into()?);
            }
            if last {
                return self.flush(db, level);
            }
            if p.count != 0 {
                let key = self.flush(db, level)?;
                self.append(db, level + 1, None, key)?;
            }
            level += 1;
            if level > 16 {
                bail!("manifest exceeds supported depth");
            }
        }
    }
}

/// Spill the preceding file's block keys only when an unseen block needs prediction.
pub fn hint_blocks(db: &Connection, key: Key, depth: u8, position: &mut u64) -> Result<()> {
    ensure!(depth < 20, "file hint too deep");
    let kind: u8 = db
        .prepare_cached("SELECT kind FROM objects WHERE key=?")?
        .query_row([key], |r| r.get(0))?;
    if kind == DATA {
        db.prepare_cached("INSERT INTO prior VALUES(?,?)")?
            .execute(rusqlite::params![*position, key])?;
        *position += 1;
        return Ok(());
    }
    ensure!(matches!(kind, FILE | FILE_INDEX), "invalid hint kind");
    let (_, raw) = store::load(db, &key)?;
    children(&raw, kind, |_, child| {
        if kind == FILE {
            db.prepare_cached("INSERT INTO prior VALUES(?,?)")?
                .execute(rusqlite::params![*position, child])?;
            *position += 1;
            Ok(())
        } else {
            hint_blocks(db, child, depth + 1, position)
        }
    })
}
