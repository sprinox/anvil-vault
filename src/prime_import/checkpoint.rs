//! 一次性导入器的外部断点。不属于仓库；仓库打开、校验、重建均不读取它。
use crate::store::{self, Key, SnapshotKind};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
struct Intent {
    destination: Key,
    source: Key,
    ordinal: i64,
    before: Key,
    after: Key,
}

fn extend(prefix: Key, snapshot_seal: Key) -> Key {
    let mut hash = blake3::Hasher::new();
    hash.update(&prefix);
    hash.update(&snapshot_seal);
    *hash.finalize().as_bytes()
}

impl Intent {
    fn load(path: &Path) -> Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            meta => ensure!(meta?.is_file(), "not a regular import checkpoint"),
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?.take(1025).read_to_end(&mut bytes)?;
        let (seal, data) = bytes
            .split_at_checked(32)
            .context("short import checkpoint")?;
        ensure!(
            bytes.len() <= 1024 && seal == blake3::derive_key("Anvil Vault PB intent v1", data),
            "invalid import checkpoint"
        );
        Ok(Some(bincode::deserialize(data)?))
    }

    fn save(&self, path: &Path) -> Result<()> {
        let data = bincode::serialize(self)?;
        let mut tmp =
            tempfile::NamedTempFile::new_in(path.parent().context("no checkpoint parent")?)?;
        tmp.write_all(&blake3::derive_key("Anvil Vault PB intent v1", &data))?;
        tmp.write_all(&data)?;
        tmp.as_file().sync_all()?;
        crate::volume::replace(&tmp.into_temp_path(), path)
    }
}

pub(super) struct Progress {
    pub(super) published: i64,
    prefix: Key,
    pending: Option<Key>,
    destination: Key,
    source: Key,
    path: PathBuf,
}

impl Progress {
    // repo 已规范化，调用者持有仓库独占锁。PB 指纹决定按 ID 排序的整个输入序列。
    pub(super) fn open(db: &Connection, repo: &Path, source: Key, total: usize) -> Result<Self> {
        let mut name = repo
            .file_name()
            .context("cannot import into filesystem root")?
            .to_owned();
        name.push(".prime-import-state");
        let path = repo.with_file_name(name);
        let destination = *blake3::hash(repo.as_os_str().as_encoded_bytes()).as_bytes();
        let intent = Intent::load(&path)
            .with_context(|| format!("reading import checkpoint {}", path.display()))?;
        let published: i64 = db.query_row(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='snapshots'),0)",
            [],
            |r| r.get(0),
        )?;
        let mut prefix = [0; 32];
        let mut pending = None;
        if let Some(i) = intent {
            ensure!(
                i.source == source && i.destination == destination,
                "import checkpoint belongs to another source or destination"
            );
            ensure!(
                i.ordinal > 0
                    && usize::try_from(i.ordinal)? <= total
                    && (published == i.ordinal || published == i.ordinal - 1),
                "snapshot history does not match import checkpoint"
            );
            // 一次顺序扫描确认整个原生快照前缀；不读文件内容，也不按每个 PB 版本重扫。
            let mut stmt = db.prepare(
                "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots ORDER BY id",
            )?;
            let mut rows = stmt.query([])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                let s = store::checked_snapshot(row)?;
                count += 1;
                ensure!(
                    s.id == count && s.metadata.kind == SnapshotKind::Imported,
                    "imported history deleted or mixed with other snapshots"
                );
                prefix = extend(prefix, row.get(6)?);
            }
            let expected = if published == i.ordinal {
                i.after
            } else {
                pending = Some(i.after);
                i.before
            };
            ensure!(
                count == published && prefix == expected,
                "published snapshot history differs from import checkpoint"
            );
        } else {
            ensure!(
                published == 0 && !db.prepare("SELECT 1 FROM snapshots LIMIT 1")?.exists([])?,
                "no import checkpoint for this non-empty or previously used repository; initialize a fresh destination"
            );
        }
        Ok(Self {
            published,
            prefix,
            pending,
            destination,
            source,
            path,
        })
    }

    // 先持久化意图，再提交原生事务。失败即停止本次导入；下次只认仓库实际发布的前缀。
    pub(super) fn stage(&mut self, ordinal: i64, seal: Key) -> Result<()> {
        ensure!(ordinal == self.published + 1, "out-of-order snapshot");
        let after = extend(self.prefix, seal);
        ensure!(
            self.pending.take().is_none_or(|expected| expected == after),
            "retried snapshot differs from the staged import checkpoint"
        );
        Intent {
            destination: self.destination,
            source: self.source,
            ordinal,
            before: self.prefix,
            after,
        }
        .save(&self.path)
        .with_context(|| format!("writing import checkpoint {}", self.path.display()))?;
        self.prefix = after;
        self.published = ordinal;
        Ok(())
    }
}
