//! 将 PB 基础文件集和增量文件集合成为本版路径表，并验证 SQL 记录之间的绑定。
use super::*;

fn read_fileset(db: &Connection, id: i64) -> Result<Vec<FileEntry>> {
    let mut statement = db.prepare(
        "SELECT f.path,f.role,f.mode,f.content,f.blob_id,
                f.blob_storage_method,f.blob_hash,f.blob_compress,f.blob_raw_size,f.blob_stored_size,
                b.id,b.storage_method,b.hash,b.compress,b.raw_size,b.stored_size
         FROM file AS f LEFT JOIN blob AS b ON b.id=f.blob_id
         WHERE f.fileset_id=? ORDER BY f.path",
    )?;
    let rows = statement.query_map([id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<Vec<u8>>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<Vec<u8>>>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, Option<i64>>(9)?,
            row.get::<_, Option<i64>>(10)?,
            row.get::<_, Option<i64>>(11)?,
            row.get::<_, Option<Vec<u8>>>(12)?,
            row.get::<_, Option<String>>(13)?,
            row.get::<_, Option<i64>>(14)?,
            row.get::<_, Option<i64>>(15)?,
        ))
    })?;
    let mut files = Vec::new();
    for row in rows {
        let (
            path,
            role,
            mode,
            content,
            blob_id,
            file_storage,
            file_hash,
            file_compression,
            file_raw_size,
            file_stored_size,
            db_blob_id,
            db_storage,
            db_hash,
            db_compression,
            db_raw_size,
            db_stored_size,
        ) = row?;
        let parts = path_parts(&path)?;
        for part in parts {
            tree::valid_name(part)?;
        }
        if role == 4 {
            ensure!(
                mode == 0 && content.is_none() && blob_id.is_none(),
                "invalid Prime removal record at {path:?}"
            );
            files.push(FileEntry {
                path,
                role,
                kind: 0,
                blob: None,
            });
            continue;
        }
        let kind = mode & FILE_TYPE_MASK;
        ensure!(
            kind == DIRECTORY || kind == REGULAR,
            "unsupported Prime Backup file type {mode:o} at {path:?}; only regular files and directories are supported"
        );
        let blob = if kind == DIRECTORY {
            ensure!(
                blob_id.is_none()
                    && file_storage.is_none()
                    && file_hash.is_none()
                    && file_compression.is_none()
                    && file_raw_size.is_none()
                    && file_stored_size.is_none()
                    && db_blob_id.is_none()
                    && content.is_none(),
                "directory record has blob data at {path:?}"
            );
            None
        } else {
            ensure!(
                content.is_none(),
                "inline file content is unsupported at {path:?}"
            );
            let blob_id = blob_id.context("regular file has no blob ID")?;
            ensure!(
                db_blob_id == Some(blob_id),
                "missing Prime blob row for {path:?}"
            );
            let storage = db_storage.context("Prime blob storage method missing")?;
            let hash = db_hash.context("Prime blob hash missing")?;
            let compression = db_compression.context("Prime blob compression missing")?;
            let raw_size = checked_size(
                db_raw_size.context("Prime blob raw size missing")?,
                "blob size",
            )?;
            let stored_size = checked_size(
                db_stored_size.context("Prime blob stored size missing")?,
                "stored blob size",
            )?;
            ensure!(
                file_storage == Some(storage)
                    && file_hash.as_ref() == Some(&hash)
                    && file_compression.as_deref() == Some(compression.as_str())
                    && file_raw_size == db_raw_size
                    && file_stored_size == db_stored_size,
                "file/blob metadata mismatch at {path:?}"
            );
            Some(Blob {
                storage,
                hash,
                compression,
                raw_size,
                stored_size,
            })
        };
        files.push(FileEntry {
            path,
            role,
            kind,
            blob,
        });
    }
    Ok(files)
}

pub(super) fn path_parts(path: &str) -> Result<Vec<&str>> {
    ensure!(
        !path.is_empty() && !path.starts_with('/') && !path.contains('\\'),
        "unsupported absolute or non-portable Prime path: {path:?}"
    );
    let parts: Vec<_> = path.split('/').collect();
    ensure!(
        parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != ".."),
        "invalid Prime path: {path:?}"
    );
    Ok(parts)
}

pub(super) fn effective_files(
    db: &Connection,
    base_id: i64,
    delta_id: i64,
) -> Result<BTreeMap<String, FileEntry>> {
    let base_relation: Option<i64> = db
        .query_row("SELECT base_id FROM fileset WHERE id=?", [base_id], |row| {
            row.get(0)
        })
        .optional()?;
    ensure!(
        base_relation == Some(0),
        "backup base fileset {base_id} is invalid"
    );
    let delta_relation: Option<i64> = db
        .query_row(
            "SELECT base_id FROM fileset WHERE id=?",
            [delta_id],
            |row| row.get(0),
        )
        .optional()?;
    ensure!(
        delta_relation == Some(base_id),
        "delta fileset {delta_id} does not refer to base fileset {base_id}"
    );
    let mut files = BTreeMap::new();
    for file in read_fileset(db, base_id)? {
        ensure!(
            file.role == 1,
            "invalid role in Prime base fileset at {:?}",
            file.path
        );
        ensure!(
            files.insert(file.path.clone(), file).is_none(),
            "duplicate Prime path"
        );
    }
    for delta in read_fileset(db, delta_id)? {
        match delta.role {
            2 | 3 => {
                files.insert(delta.path.clone(), delta);
            }
            4 => {
                files.remove(&delta.path);
            }
            role => bail!("invalid Prime delta role {role} at {:?}", delta.path),
        }
    }
    Ok(files)
}
