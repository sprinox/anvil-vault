//! Portable, independently readable mirror. Immutable packed payloads; two sealed catalogs.
use crate::{
    backup, maintenance, restore,
    store::{self, Key},
};
use anyhow::{Context, Result, bail, ensure};
use bincode::Options as _;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
mod reader;

const MAGIC: &[u8; 8] = b"AVPACK01";
const FULL: usize = 64 << 20;
const SMALL: usize = 1 << 20;
const MAX_CATALOG: usize = 256 << 20;
const CURRENT: &str = "CURRENT.avc";
#[derive(Clone, Serialize, Deserialize)]
struct Pack {
    hash: Key,
    len: u32,
}
impl Pack {
    fn filename(&self) -> String {
        format!("{}.avp", crate::hex_encode(&self.hash))
    }
}
#[derive(Serialize, Deserialize)]
struct Entry {
    id: i64,
    refs: i64,
    key: Key,
    kind: u8,
    size: u32,
    codec: u8,
    inner: u32,
    seal: Key,
    pack: u32,
    offset: u32,
    len: u32,
}
#[derive(Serialize, Deserialize)]
struct Snapshot {
    id: i64,
    time: i64,
    root: Key,
    seal: Key,
    kind: String,
    note: String,
    metadata_seal: Key,
}
#[derive(Serialize, Deserialize, Default)]
struct Catalog {
    source: Key,
    packs: Vec<Pack>,
    objects: Vec<Entry>,
    snapshots: Vec<Snapshot>,
    tail: Vec<u8>,
}
fn wire() -> impl bincode::Options {
    bincode::DefaultOptions::new()
        .with_varint_encoding()
        .with_limit(MAX_CATALOG as u64)
        .reject_trailing_bytes()
}
fn regular(path: &Path) -> Result<u64> {
    let m = backup::metadata(path)?;
    ensure!(m.is_file(), "not an ordinary file: {}", path.display());
    Ok(m.len())
}
fn load(path: &Path) -> Result<Catalog> {
    ensure!(
        regular(path)? <= (MAX_CATALOG + 40) as u64,
        "catalog too large"
    );
    let bytes = fs::read(path)?;
    ensure!(
        bytes.len() >= 40
            && &bytes[..8] == MAGIC
            && blake3::hash(&bytes[40..]).as_bytes() == &bytes[8..40],
        "damaged archive catalog"
    );
    let mut decoded = Vec::new();
    zstd::stream::read::Decoder::new(&bytes[40..])?
        .take((MAX_CATALOG + 1) as u64)
        .read_to_end(&mut decoded)?;
    ensure!(decoded.len() <= MAX_CATALOG, "catalog expands beyond limit");
    let cat: Catalog = wire().deserialize(&decoded)?;
    cat.validate()?;
    Ok(cat)
}
impl Catalog {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.tail.len() < SMALL && self.packs.len() < u32::MAX as usize,
            "invalid pack inventory"
        );
        let mut names = HashSet::new();
        for p in &self.packs {
            ensure!(
                p.len > 0 && p.len as usize <= FULL && names.insert(p.hash),
                "invalid or duplicate pack"
            )
        }
        let mut prev = 0;
        for e in &self.objects {
            ensure!(
                e.id > prev
                    && e.refs > 0
                    && e.kind <= 4
                    && e.size as usize <= crate::region::MAX_REGION
                    && e.len as usize <= crate::region::MAX_REGION
                    && e.inner as usize <= crate::region::MAX_WIRE,
                "invalid object"
            );
            prev = e.id;
            let n = if e.pack == u32::MAX {
                self.tail.len()
            } else {
                self.packs
                    .get(e.pack as usize)
                    .context("missing pack descriptor")?
                    .len as usize
            };
            ensure!(
                (e.offset as u64 + e.len as u64) <= n as u64,
                "object outside pack"
            );
        }
        let mut prev = 0;
        for s in &self.snapshots {
            ensure!(s.id > prev && s.note.len() <= 4096, "invalid snapshot");
            prev = s.id;
        }
        Ok(())
    }
}
fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap();
    let mut f = tempfile::Builder::new()
        .prefix(".av-writing-")
        .tempfile_in(parent)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist(path)?;
    restore::sync_directory(parent)
}
fn hash_file(path: &Path, len: u32) -> Result<()> {
    ensure!(
        regular(path)? == u64::from(len),
        "unexpected pack size: {}",
        path.display()
    );
    Ok(())
}
fn check_pack(root: &Path, p: &Pack) -> Result<()> {
    let path = root.join(p.filename());
    hash_file(&path, p.len)?;
    let mut h = blake3::Hasher::new();
    h.update_reader(File::open(path)?)?;
    ensure!(
        h.finalize().as_bytes() == &p.hash,
        "damaged archive pack {}",
        p.filename()
    );
    Ok(())
}
fn seal(root: &Path, buf: &mut Vec<u8>, cat: &mut Catalog) -> Result<u32> {
    ensure!(!buf.is_empty(), "cannot seal an empty archive pack");
    let p = Pack {
        hash: *blake3::hash(buf).as_bytes(),
        len: buf.len().try_into()?,
    };
    let index = if let Some((index, existing)) = cat
        .packs
        .iter()
        .enumerate()
        .find(|(_, existing)| existing.hash == p.hash)
    {
        ensure!(existing.len == p.len, "pack hash has inconsistent length");
        check_pack(root, &p)?;
        index.try_into()?
    } else {
        let path = root.join(p.filename());
        if path.try_exists()? {
            check_pack(root, &p)?;
        } else {
            let mut f = tempfile::Builder::new()
                .prefix(".av-writing-")
                .tempfile_in(root)?;
            f.write_all(buf)?;
            f.as_file().sync_all()?;
            f.persist_noclobber(path)?;
        }
        let index = cat.packs.len().try_into()?;
        cat.packs.push(p);
        index
    };
    buf.clear();
    Ok(index)
}
fn build(db: &Connection, dir: &Path, previous: Option<&Catalog>) -> Result<Catalog> {
    let mut cat = Catalog::default();
    let mut reuse = HashMap::new();
    if let Some(old) = previous {
        for e in &old.objects {
            reuse.insert(e.key, e);
        }
    }
    let mut slots = HashMap::new();
    let mut buf = Vec::new();
    let mut pending = Vec::new();
    let mut q=db.prepare("SELECT o.id,o.refs,o.key,o.kind,f.size,f.codec,f.inner_size,f.seal FROM objects o LEFT JOIN frames f USING(id) ORDER BY o.id")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        let mut e = Entry {
            id: r.get(0)?,
            refs: r.get(1)?,
            key: r.get(2)?,
            kind: r.get(3)?,
            size: r.get(4)?,
            codec: r.get(5)?,
            inner: r.get(6)?,
            seal: r.get(7)?,
            pack: u32::MAX,
            offset: 0,
            len: 0,
        };
        if let Some(old) = reuse.get(&e.key).filter(|o| {
            o.seal == e.seal
                && o.kind == e.kind
                && o.size == e.size
                && o.codec == e.codec
                && o.inner == e.inner
                && o.pack != u32::MAX
        }) {
            let pack = &previous.unwrap().packs[old.pack as usize];
            e.pack = if let Some(n) = slots.get(&old.pack) {
                *n
            } else {
                let n = cat.packs.len().try_into()?;
                check_pack(dir, pack)?;
                cat.packs.push(pack.clone());
                slots.insert(old.pack, n);
                n
            };
            e.offset = old.offset;
            e.len = old.len;
        } else {
            let (_, _, f, seal_key) = store::stored_sealed(db, &e.key)?;
            ensure!(seal_key == e.seal, "source seal changed");
            let raw = f.bytes;
            if !buf.is_empty() && buf.len() + raw.len() > FULL {
                flush(dir, &mut cat, &mut buf, &mut pending)?;
            }
            e.offset = buf.len().try_into()?;
            e.len = raw.len().try_into()?;
            buf.extend_from_slice(&raw);
            pending.push(cat.objects.len());
        }
        cat.objects.push(e);
    }
    if buf.len() >= SMALL {
        flush(dir, &mut cat, &mut buf, &mut pending)?
    } else {
        cat.tail = buf;
    }
    let mut q = db.prepare(
        "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots ORDER BY id",
    )?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        let info = store::checked_snapshot(r)?;
        cat.snapshots.push(Snapshot {
            id: info.id,
            time: info.created,
            root: info.root,
            seal: r.get(3)?,
            kind: info.metadata.kind.as_str().to_owned(),
            note: info.metadata.note,
            metadata_seal: r.get(6)?,
        });
    }
    cat.validate()?;
    Ok(cat)
}
fn flush(dir: &Path, cat: &mut Catalog, buf: &mut Vec<u8>, pending: &mut Vec<usize>) -> Result<()> {
    let n = seal(dir, buf, cat)?;
    for i in pending.drain(..) {
        cat.objects[i].pack = n;
    }
    Ok(())
}

const RESCUE: &str = "RESCUE.avc";
const LOCK: &str = "archive.lock";
fn lock(root: &Path, writer: bool) -> Result<File> {
    ensure!(
        backup::metadata(root)?.is_dir(),
        "expected archive directory"
    );
    let path = root.join(LOCK);
    // External copies may be on a read-only volume. The catalog is not the lock inode.
    let f = if writer {
        if path.try_exists()? {
            regular(&path)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?
    } else {
        regular(&path)?;
        File::open(path)?
    };
    if writer {
        f.try_lock()
    } else {
        f.try_lock_shared()
    }
    .context("archive busy")?;
    Ok(f)
}
fn block(n: u64) -> u64 {
    n.max(1).div_ceil(4096) * 4096
}
fn is_pack(n: &str) -> bool {
    n.len() == 68
        && n.ends_with(".avp")
        && n.as_bytes()[..64]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}
fn inventory(root: &Path) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    for item in fs::read_dir(root)? {
        let item = item?;
        let name = item.file_name();
        let n = name.to_str().context("unexpected archive filename")?;
        ensure!(
            matches!(n, CURRENT | RESCUE | LOCK) || is_pack(n) || n.starts_with(".av-writing-"),
            "foreign file in export destination: {n}"
        );
        regular(&item.path())?;
        all.push(item.path());
    }
    Ok(all)
}
fn names(paths: &[PathBuf]) -> HashSet<OsString> {
    paths
        .iter()
        .filter_map(|path| path.file_name().map(OsString::from))
        .collect()
}
fn cleanup_unpublished(root: &Path, keep: &HashSet<OsString>) -> Result<()> {
    for item in fs::read_dir(root)? {
        let item = item?;
        let name = item.file_name();
        let text = name.to_str().context("unexpected archive filename")?;
        if !keep.contains(&name) && (is_pack(text) || text.starts_with(".av-writing-")) {
            fs::remove_file(item.path())?;
        }
    }
    restore::sync_directory(root)
}
fn fail_before_publish<T>(
    root: &Path,
    keep: &HashSet<OsString>,
    error: anyhow::Error,
) -> Result<T> {
    match cleanup_unpublished(root, keep) {
        Ok(()) => Err(error),
        Err(cleanup) => Err(error.context(format!(
            "failed to clean unpublished archive files: {cleanup:#}"
        ))),
    }
}
fn encode(cat: &Catalog) -> Result<Vec<u8>> {
    let wire = wire().serialize(cat)?;
    let payload = zstd::stream::encode_all(wire.as_slice(), 3)?;
    ensure!(
        payload.len() <= MAX_CATALOG,
        "compressed catalog exceeds limit"
    );
    let mut bytes = Vec::with_capacity(40 + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(blake3::hash(&payload).as_bytes());
    bytes.extend(payload);
    Ok(bytes)
}
fn dest_path(src: &Path, out: &Path) -> Result<PathBuf> {
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let root = parent.join(out.file_name().context("expected archive directory name")?);
    let src = src.canonicalize()?;
    ensure!(
        !root.starts_with(&src) && !src.starts_with(&root),
        "archive and source must be disjoint"
    );
    Ok(root)
}
pub fn export(db: &mut Connection, repo: &Path, out: &Path) -> Result<()> {
    let root = dest_path(repo, out)?;
    let first = match fs::create_dir(&root) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e.into()),
    };
    ensure!(
        backup::metadata(&root)?.is_dir(),
        "invalid archive directory"
    );
    if !first && !root.join(LOCK).is_file() {
        ensure!(
            fs::read_dir(&root)?.next().is_none(),
            "export destination must be new, empty or an existing pack archive"
        );
    }
    let _lock = lock(&root, true)?;
    let existing = inventory(&root)?;
    let initial_names = names(&existing);
    let current = root.join(CURRENT);
    let rescue = root.join(RESCUE);
    let previous = if current.try_exists()? {
        Some(load(&current)?)
    } else {
        ensure!(
            !rescue.try_exists()?,
            "missing primary catalog; inspect RESCUE before updating"
        );
        None
    };
    let src = repo.canonicalize()?;
    let source = *blake3::hash(src.as_os_str().as_encoded_bytes()).as_bytes();
    if let Some(prev) = &previous {
        ensure!(
            prev.source == source,
            "archive is bound to another source path; choose a new directory"
        );
    }
    let prepared = (|| -> Result<(Catalog, Vec<u8>, u64, u64, u64)> {
        let tx = db.transaction()?;
        let mut cat = build(&tx, &root, previous.as_ref())?;
        cat.source = source;
        let limit = block(fs::metadata(repo.join("vault.db"))?.len());
        tx.commit()?;
        let bytes = encode(&cat)?;
        let payload_bytes: u64 = cat.packs.iter().map(|p| u64::from(p.len)).sum();
        let logical = payload_bytes + 2 * bytes.len() as u64;
        let allocated = cat.packs.iter().map(|p| block(p.len.into())).sum::<u64>()
            + 2 * block(bytes.len() as u64)
            + block(0);
        ensure!(
            allocated <= limit,
            "4 KiB size guard: archive {allocated} > source DB {limit}; no new catalog published"
        );
        // Sync new pack directory entries before publishing a catalog referring to them, even
        // on retry after an interrupted export. A redundant copy is refreshed only after commit.
        restore::sync_directory(&root)?;
        restore::sync_directory(root.parent().unwrap())?;
        Ok((cat, bytes, logical, allocated, limit))
    })();
    let (cat, bytes, logical, allocated, limit) = match prepared {
        Ok(value) => value,
        Err(error) => return fail_before_publish(&root, &initial_names, error),
    };
    for path in [&current, &rescue] {
        if !path.try_exists()? || fs::read(path)? != bytes {
            atomic(path, &bytes)?;
        }
    }
    let kept: HashSet<_> = cat.packs.iter().map(Pack::filename).collect();
    for path in existing {
        let name = path.file_name().unwrap().to_str().unwrap();
        if (is_pack(name) && !kept.contains(name)) || name.starts_with(".av-writing-") {
            fs::remove_file(path)?;
        }
    }
    restore::sync_directory(&root)?;
    println!(
        "snapshots={} objects={} packs={} files={} logical_bytes={logical} allocated_4k_estimate={allocated} source_db_4k={limit}",
        cat.snapshots.len(),
        cat.objects.len(),
        cat.packs.len(),
        cat.packs.len() + 3
    );
    Ok(())
}
pub fn command(cmd: &str, root: &Path, args: &[OsString]) -> Result<()> {
    let _guard = lock(root, false)?;
    let (backup, args) = if args.first().is_some_and(|a| a == "--rescue") {
        (true, &args[1..])
    } else {
        (false, args)
    };
    let cat = load(&root.join(if backup { RESCUE } else { CURRENT }))?;
    let packs_checked = matches!(cmd, "packed-verify" | "packed-restore");
    if packs_checked {
        for p in &cat.packs {
            check_pack(root, p)?;
        }
    }
    let mut db = reader::open(root, &cat, packs_checked)?;
    match (cmd, args) {
        ("packed-list", []) => {
            let mut q = db.prepare(
                "SELECT id,created,root,seal,kind,note,metadata_seal FROM snapshots ORDER BY id",
            )?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                println!("{}", store::checked_snapshot(r)?.record());
            }
        }
        ("packed-verify", []) => {
            let (s, o) = maintenance::verify(&mut db)?;
            println!("verified {s} snapshots, {o} objects");
        }
        ("packed-restore", [id, out]) | ("packed-restore", [id, out, _]) => {
            let durable = args.len() == 3;
            ensure!(!durable || args[2] == "--durable", "expected --durable");
            restore::restore(
                &mut db,
                root,
                id.to_str().context("invalid id")?.parse()?,
                Path::new(out),
                durable,
            )?;
        }
        _ => bail!(crate::USAGE),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backup,
        codec::{CompressionMode, Options},
        store,
    };
    use std::collections::HashSet;

    fn make_repo(temp: &tempfile::TempDir) -> Result<(PathBuf, PathBuf, PathBuf)> {
        let repo = temp.path().join("repo");
        let world = temp.path().join("world");
        let archive = temp.path().join("archive");
        fs::create_dir(&world)?;
        store::init(&repo)?;
        Ok((repo, world, archive))
    }

    #[test]
    fn small_incremental_exports_do_not_create_pack_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (repo, world, archive) = make_repo(&temp)?;
        fs::write(world.join("level.dat"), b"one")?;
        let mut db = store::open(&repo)?;
        backup::run(&mut db, &repo, &world, Options::default())?;
        export(&mut db, &repo, &archive)?;
        let first_files = inventory(&archive)?
            .into_iter()
            .map(|path| path.file_name().unwrap().to_owned())
            .collect::<HashSet<_>>();
        let first = load(&archive.join(CURRENT))?;
        assert!(first.packs.is_empty());

        fs::write(world.join("level.dat"), b"two")?;
        backup::run(&mut db, &repo, &world, Options::default())?;
        export(&mut db, &repo, &archive)?;
        let second_files = inventory(&archive)?
            .into_iter()
            .map(|path| path.file_name().unwrap().to_owned())
            .collect::<HashSet<_>>();
        let second = load(&archive.join(CURRENT))?;
        assert!(second.packs.is_empty());
        assert_eq!(first_files, second_files);
        assert!(second.tail.len() < SMALL);
        Ok(())
    }

    #[test]
    fn large_incremental_exports_reuse_immutable_packs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (repo, world, archive) = make_repo(&temp)?;
        let mut bytes = vec![0u8; 2 << 20];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for byte in &mut bytes {
            state ^= state << 7;
            state ^= state >> 9;
            state ^= state << 8;
            *byte = (state >> 24) as u8;
        }
        fs::write(world.join("large.bin"), &bytes)?;
        let mut db = store::open(&repo)?;
        let cfg = Options {
            mode: CompressionMode::Store,
            mca: false,
            ..Options::default()
        };
        backup::run(&mut db, &repo, &world, cfg)?;
        export(&mut db, &repo, &archive)?;
        let first = load(&archive.join(CURRENT))?;
        assert!(!first.packs.is_empty());
        let first_pack_files = inventory(&archive)?
            .into_iter()
            .filter(|path| is_pack(path.file_name().unwrap().to_str().unwrap()))
            .count();

        for n in 0..32u8 {
            fs::write(world.join("change"), [n])?;
            backup::run(&mut db, &repo, &world, cfg)?;
        }
        export(&mut db, &repo, &archive)?;
        let second = load(&archive.join(CURRENT))?;
        let second_pack_files = inventory(&archive)?
            .into_iter()
            .filter(|path| is_pack(path.file_name().unwrap().to_str().unwrap()))
            .count();
        assert!(second_pack_files <= first_pack_files + 2);
        assert_eq!(second_pack_files, second.packs.len());

        let files_before = inventory(&archive)?
            .into_iter()
            .map(|path| path.file_name().unwrap().to_owned())
            .collect::<HashSet<_>>();
        export(&mut db, &repo, &archive)?;
        let files_after = inventory(&archive)?
            .into_iter()
            .map(|path| path.file_name().unwrap().to_owned())
            .collect::<HashSet<_>>();
        assert_eq!(files_before, files_after);
        command("packed-verify", &archive, &[])?;
        Ok(())
    }

    #[test]
    fn rescue_catalog_restores_after_primary_catalog_damage() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (repo, world, archive) = make_repo(&temp)?;
        fs::write(world.join("level.dat"), b"safe")?;
        let mut db = store::open(&repo)?;
        backup::run(&mut db, &repo, &world, Options::default())?;
        export(&mut db, &repo, &archive)?;
        fs::write(archive.join(CURRENT), b"damaged")?;
        assert!(load(&archive.join(CURRENT)).is_err());
        let rescued = load(&archive.join(RESCUE))?;
        assert_eq!(rescued.snapshots.len(), 1);
        let output = temp.path().join("restored");
        command(
            "packed-restore",
            &archive,
            &[
                OsString::from("--rescue"),
                OsString::from("1"),
                output.as_os_str().to_owned(),
            ],
        )?;
        assert_eq!(fs::read(output.join("level.dat"))?, b"safe");
        Ok(())
    }

    #[test]
    fn sealing_duplicate_content_reuses_the_existing_pack_index() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bytes = b"same pack".to_vec();
        let hash = *blake3::hash(&bytes).as_bytes();
        fs::write(
            temp.path()
                .join(format!("{}.avp", crate::hex_encode(&hash))),
            &bytes,
        )?;
        let mut catalog = Catalog {
            packs: vec![Pack {
                hash,
                len: bytes.len().try_into()?,
            }],
            ..Catalog::default()
        };
        let mut buffer = bytes;
        assert_eq!(seal(temp.path(), &mut buffer, &mut catalog)?, 0);
        assert!(buffer.is_empty());
        assert_eq!(catalog.packs.len(), 1);
        Ok(())
    }

    #[test]
    fn cleanup_unpublished_files_preserves_previous_generation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let old = temp.path().join(format!("{}.avp", "a".repeat(64)));
        let new = temp.path().join(format!("{}.avp", "b".repeat(64)));
        let writing = temp.path().join(".av-writing-test");
        fs::write(&old, b"old")?;
        fs::write(&new, b"new")?;
        fs::write(&writing, b"partial")?;
        let keep = HashSet::from([old.file_name().unwrap().to_owned()]);
        cleanup_unpublished(temp.path(), &keep)?;
        assert!(old.exists());
        assert!(!new.exists());
        assert!(!writing.exists());
        Ok(())
    }
}
