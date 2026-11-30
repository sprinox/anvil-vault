use super::*;
use crate::{restore, store};
use std::fs;
use std::io::Write;

struct Fixture {
    root: tempfile::TempDir,
    repo: PathBuf,
    fingerprint: Key,
    pack_two: PathBuf,
}

pub(super) fn blob_hash(raw: &[u8]) -> Vec<u8> {
    blake3::hash(raw).as_bytes().to_vec()
}

#[test]
fn hash_methods_match_known_vectors_and_reject_bad_lengths() -> Result<()> {
    assert_eq!(
        hex(&PrimeHasher::new("xxh128")?.finish()),
        "99aa06d3014798d86001c324468d497f"
    );
    assert_eq!(PrimeHasher::output_size("md5")?, 16);
    assert_eq!(PrimeHasher::output_size("blake3")?, 32);
    assert!(PrimeHasher::output_size("unknown").is_err());
    Ok(())
}

fn add_direct(root: &Path, raw: &[u8]) -> Result<()> {
    let hash = blob_hash(raw);
    let path = blob_path(root, &hash);
    fs::create_dir_all(path.parent().context("blob parent")?)?;
    fs::write(path, raw)?;
    Ok(())
}

#[test]
fn loose_parent_requires_matching_source_bytes_and_verified_chain() -> Result<()> {
    use crate::{codec::Frame, store::ParentSource};
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("vault");
    store::init(&repo)?;
    let db = store::open(&repo)?;
    let raw = vec![0; 8192];
    let key = store::digest(tree::DATA, &raw);
    let blob = Blob {
        storage: 1,
        hash: blob_hash(&raw),
        compression: "plain".into(),
        raw_size: raw.len() as u64,
        stored_size: raw.len() as u64,
    };
    add_direct(tmp.path(), &raw)?;
    store::insert(
        &db,
        key,
        tree::DATA,
        raw.len(),
        Frame {
            tag: 13,
            inner: raw.len(),
            bytes: raw.clone(),
        },
    )?;
    let mut source = LooseParents::new(tmp.path(), "blake3");
    source.register(key, &blob);
    let cache = store::RegionParents::default();
    let load = |source: &LooseParents<'_>| {
        cache.decode(
            store::DecodeJob::read_for_extension(&db, key)?.unwrap(),
            Some(source),
        )
    };
    assert!(source.receipt(&key).unwrap().get().is_none());
    assert_eq!(load(&source)?.as_slice(), raw);
    assert_eq!(source.stored_bytes.load(Ordering::Relaxed), 0);
    assert_eq!(load(&source)?.as_slice(), raw);
    assert_eq!(
        source.stored_bytes.load(Ordering::Relaxed),
        blob.stored_size
    );
    let changed = vec![42; raw.len()];
    fs::write(blob_path(tmp.path(), &blob.hash), &changed)?;
    assert!(
        load(&source)
            .unwrap_err()
            .to_string()
            .contains("Prime blob content hash mismatch")
    );
    // An internally consistent PB blob must also match the expected Vault key.
    add_direct(tmp.path(), &changed)?;
    source.entries.get_mut(&key).unwrap().0.hash = blob_hash(&changed);
    assert!(
        load(&source)
            .unwrap_err()
            .to_string()
            .contains("Prime region parent content mismatch")
    );
    db.execute("UPDATE frames SET seal=zeroblob(32)", [])?;
    assert!(store::DecodeJob::read_for_extension(&db, key).is_err());
    Ok(())
}

pub(super) fn add_chunk_pack(root: &Path, id: i64, chunks: &[&[u8]]) -> Result<Vec<(i64, u64)>> {
    let path = pack_path(root, id);
    fs::create_dir_all(path.parent().context("pack parent")?)?;
    let mut pack = File::create(path)?;
    let mut entries = Vec::new();
    let mut offset = 0u64;
    for bytes in chunks {
        pack.write_all(bytes)?;
        entries.push((i64::try_from(bytes.len())?, offset));
        offset += bytes.len() as u64;
    }
    Ok(entries)
}

fn fixture() -> Result<Fixture> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("prime");
    fs::create_dir_all(&source)?;
    fs::create_dir_all(source.join("blobs"))?;
    fs::create_dir_all(source.join("packs"))?;

    let alpha = b"alpha";
    let bravo = b"bravo";
    let chunk_one = b"chunk-one";
    let chunk_two = b"chunk-two";
    let chunk_three = b"chunk-three";
    add_direct(&source, alpha)?;
    add_direct(&source, bravo)?;
    let pack_one_entries = add_chunk_pack(&source, 1, &[chunk_one, chunk_two])?;
    let pack_two_entries = add_chunk_pack(&source, 2, &[chunk_three])?;
    let pack_two = pack_path(&source, 2);

    let alpha_hash = blob_hash(alpha);
    let bravo_hash = blob_hash(bravo);
    let first_blob = [chunk_one.as_slice(), chunk_two.as_slice()].concat();
    let second_blob = [chunk_one.as_slice(), chunk_three.as_slice()].concat();
    let first_blob_hash = blob_hash(&first_blob);
    let second_blob_hash = blob_hash(&second_blob);
    let c1_hash = blob_hash(chunk_one);
    let c2_hash = blob_hash(chunk_two);
    let c3_hash = blob_hash(chunk_three);
    let db_path = source.join(DB_NAME);
    let db = Connection::open(&db_path)?;
    db.execute_batch(
        "CREATE TABLE db_meta(magic INTEGER PRIMARY KEY,version INTEGER,hash_method TEXT);
         INSERT INTO db_meta VALUES(0,4,'blake3');
         CREATE TABLE backup(id INTEGER PRIMARY KEY,timestamp INTEGER,timestamp_ns_part INTEGER,
             fileset_id_base INTEGER,fileset_id_delta INTEGER,file_count INTEGER,file_raw_size_sum INTEGER);
         CREATE TABLE fileset(id INTEGER PRIMARY KEY,base_id INTEGER);
         CREATE TABLE file(fileset_id INTEGER,path TEXT,role INTEGER,mode INTEGER,content BLOB,
             blob_id INTEGER,blob_storage_method INTEGER,blob_hash BLOB,blob_compress TEXT,
             blob_raw_size INTEGER,blob_stored_size INTEGER,PRIMARY KEY(fileset_id,path));
         CREATE TABLE blob(id INTEGER PRIMARY KEY,storage_method INTEGER,hash BLOB,compress TEXT,
             raw_size INTEGER,stored_size INTEGER);
         CREATE TABLE chunk(id INTEGER PRIMARY KEY,hash BLOB,compress TEXT,raw_size INTEGER,
             stored_size INTEGER,pack_id INTEGER,pack_offset INTEGER);
         CREATE TABLE chunk_group_chunk_binding(chunk_group_id INTEGER,chunk_offset INTEGER,chunk_id INTEGER);
         CREATE TABLE blob_chunk_group_binding(blob_id INTEGER,chunk_group_offset INTEGER,chunk_group_id INTEGER);",
    )?;

    let a_raw_size = alpha.len() as i64;
    let b_raw_size = first_blob.len() as i64;
    let next_b_size = second_blob.len() as i64;
    db.execute("INSERT INTO fileset VALUES(1,0)", [])?;
    db.execute("INSERT INTO fileset VALUES(2,1)", [])?;
    db.execute("INSERT INTO fileset VALUES(3,1)", [])?;
    db.execute(
        "INSERT INTO backup VALUES(1,100,0,1,2,3,?)",
        [a_raw_size + b_raw_size],
    )?;
    db.execute(
        "INSERT INTO backup VALUES(2,101,0,1,3,3,?)",
        [bravo.len() as i64 + next_b_size],
    )?;

    db.execute(
        "INSERT INTO blob VALUES(1,1,?,'plain',?,?)",
        params![alpha_hash, alpha.len() as i64, alpha.len() as i64],
    )?;
    db.execute(
        "INSERT INTO blob VALUES(2,2,?,'plain',?,?)",
        params![
            first_blob_hash,
            first_blob.len() as i64,
            first_blob.len() as i64
        ],
    )?;
    db.execute(
        "INSERT INTO blob VALUES(3,1,?,'plain',?,?)",
        params![bravo_hash, bravo.len() as i64, bravo.len() as i64],
    )?;
    db.execute(
        "INSERT INTO blob VALUES(4,2,?,'plain',?,?)",
        params![
            second_blob_hash,
            second_blob.len() as i64,
            second_blob.len() as i64
        ],
    )?;

    let row = |fileset_id: i64,
               path: &str,
               role: i64,
               mode: i64,
               blob_id: Option<i64>,
               storage: Option<i64>,
               hash: Option<&[u8]>,
               compression: Option<&str>,
               raw_size: Option<i64>,
               stored_size: Option<i64>| {
        db.execute(
            "INSERT INTO file VALUES(?,?,?,?,NULL,?,?,?,?,?,?)",
            params![
                fileset_id,
                path,
                role,
                mode,
                blob_id,
                storage,
                hash,
                compression,
                raw_size,
                stored_size
            ],
        )
    };
    row(1, "world", 1, 0o40777, None, None, None, None, None, None)?;
    row(
        1,
        "world/a.txt",
        1,
        0o100666,
        Some(1),
        Some(1),
        Some(&alpha_hash),
        Some("plain"),
        Some(alpha.len() as i64),
        Some(alpha.len() as i64),
    )?;
    row(
        1,
        "world/b.bin",
        1,
        0o100666,
        Some(2),
        Some(2),
        Some(&first_blob_hash),
        Some("plain"),
        Some(first_blob.len() as i64),
        Some(first_blob.len() as i64),
    )?;
    row(
        3,
        "world/a.txt",
        2,
        0o100666,
        Some(3),
        Some(1),
        Some(&bravo_hash),
        Some("plain"),
        Some(bravo.len() as i64),
        Some(bravo.len() as i64),
    )?;
    row(
        3,
        "world/b.bin",
        2,
        0o100666,
        Some(4),
        Some(2),
        Some(&second_blob_hash),
        Some("plain"),
        Some(second_blob.len() as i64),
        Some(second_blob.len() as i64),
    )?;

    for (id, hash, raw, stored, pack, offset) in [
        (
            1,
            c1_hash,
            chunk_one.len() as i64,
            pack_one_entries[0].0,
            1,
            pack_one_entries[0].1,
        ),
        (
            2,
            c2_hash,
            chunk_two.len() as i64,
            pack_one_entries[1].0,
            1,
            pack_one_entries[1].1,
        ),
        (
            3,
            c3_hash,
            chunk_three.len() as i64,
            pack_two_entries[0].0,
            2,
            pack_two_entries[0].1,
        ),
    ] {
        db.execute(
            "INSERT INTO chunk VALUES(?,?,'plain',?,?,?,?)",
            params![id, hash, raw, stored, pack, offset as i64],
        )?;
    }
    db.execute("INSERT INTO chunk_group_chunk_binding VALUES(10,0,1)", [])?;
    db.execute(
        "INSERT INTO chunk_group_chunk_binding VALUES(10,?,2)",
        [chunk_one.len() as i64],
    )?;
    db.execute("INSERT INTO chunk_group_chunk_binding VALUES(11,0,1)", [])?;
    db.execute(
        "INSERT INTO chunk_group_chunk_binding VALUES(11,?,3)",
        [chunk_one.len() as i64],
    )?;
    db.execute("INSERT INTO blob_chunk_group_binding VALUES(2,0,10)", [])?;
    db.execute("INSERT INTO blob_chunk_group_binding VALUES(4,0,11)", [])?;
    db.execute_batch("ALTER TABLE backup ADD COLUMN comment TEXT; UPDATE backup SET comment='init world' WHERE id=1")?;
    db.close().map_err(|(_, err)| err)?;

    let repo = root.path().join("vault");
    store::init(&repo)?;
    let fingerprint = database_fingerprint(&db_path)?;
    Ok(Fixture {
        root,
        repo,
        fingerprint,
        pack_two,
    })
}

#[test]
fn imports_history_from_database_and_reuses_shared_chunks() -> Result<()> {
    let fixture = fixture()?;
    let source = fixture.root.path().join("prime");
    let mut db = store::open(&fixture.repo)?;
    let mut events = Vec::new();
    run(
        &mut db,
        &fixture.repo,
        &source,
        fixture.fingerprint,
        Options {
            strict: true,
            ..Options::default()
        },
        crate::resources::WorkerBudget::new(None, None)?,
        |event| {
            events.push((
                event.source_id,
                event.status,
                event.logical_bytes,
                event.chunk_cache_hits,
                event.unique_chunks_decoded,
            ));
            Ok(())
        },
    )?;
    let first = store::snapshot_info(&db, 1)?;
    assert_eq!(first.metadata.note, "init world");
    assert_eq!(first.metadata.kind, store::SnapshotKind::Imported);
    assert_eq!(first.created, 100);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0], (1, "imported", Some(23), Some(0), Some(2)));
    assert_eq!(events[1], (2, "imported", Some(25), Some(1), Some(1)));

    let first = fixture.root.path().join("restored-first");
    let second = fixture.root.path().join("restored-second");
    restore::run(&mut db, &fixture.repo, 1, &first)?;
    restore::run(&mut db, &fixture.repo, 2, &second)?;
    assert_eq!(fs::read(first.join("world/a.txt"))?, b"alpha");
    assert_eq!(fs::read(first.join("world/b.bin"))?, b"chunk-onechunk-two");
    assert_eq!(fs::read(second.join("world/a.txt"))?, b"bravo");
    assert_eq!(
        fs::read(second.join("world/b.bin"))?,
        b"chunk-onechunk-three"
    );

    let mut resumed = Vec::new();
    run(
        &mut db,
        &fixture.repo,
        &source,
        fixture.fingerprint,
        Options::default(),
        crate::resources::WorkerBudget::new(None, None)?,
        |event| {
            resumed.push(event.status);
            Ok(())
        },
    )?;
    assert_eq!(resumed, ["resumed", "resumed"]);
    assert!(fixture.pack_two.is_file());
    Ok(())
}

fn import_events(repo: &Path, source: &Path) -> Result<Vec<&'static str>> {
    let mut db = store::open(repo)?;
    let mut events = Vec::new();
    run(
        &mut db,
        repo,
        source,
        database_fingerprint(&source.join(DB_NAME))?,
        Options::default(),
        crate::resources::WorkerBudget::new(None, None)?,
        |e| {
            events.push(e.status);
            Ok(())
        },
    )?;
    Ok(events)
}

#[test]
fn identical_versions_at_the_same_time_are_distinct_native_snapshots() -> Result<()> {
    let f = fixture()?;
    let src = f.root.path().join("prime");
    Connection::open(src.join(DB_NAME))?.execute("INSERT INTO backup SELECT 42,timestamp,timestamp_ns_part,fileset_id_base,fileset_id_delta,file_count,file_raw_size_sum,comment FROM backup WHERE id=2", [])?;
    assert_eq!(import_events(&f.repo, &src)?, ["imported"; 3]);
    let db = store::open(&f.repo)?;
    let a = store::snapshot_info(&db, 2)?;
    let b = store::snapshot_info(&db, 3)?;
    assert_eq!(
        (a.root, a.created, a.metadata.note),
        (b.root, b.created, b.metadata.note)
    );
    assert_eq!(import_events(&f.repo, &src)?, ["resumed"; 3]);
    Ok(())
}

#[test]
fn import_crash_child() -> Result<()> {
    let Some(parent) = std::env::var_os("ANVIL_TEST_PB_CRASH_ROOT") else {
        return Ok(());
    };
    let parent = PathBuf::from(parent);
    import_events(&parent.join("vault"), &parent.join("prime"))?;
    bail!("fault injection did not fire")
}

#[test]
fn checkpoint_resumes_only_the_generation_actually_published() -> Result<()> {
    for point in ["before-index", "after-index", "after-current"] {
        let f = fixture()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "prime_import::tests::import_crash_child"])
            .env("ANVIL_TEST_PB_CRASH_ROOT", f.root.path())
            .env("ANVIL_TEST_VOLUME_EXIT", point)
            .output()?;
        assert_eq!(status.status.code(), Some(87), "{status:?}");
        crate::volume::rebuild(&f.repo)?;
        let expected = if point == "after-current" {
            "resumed"
        } else {
            "imported"
        };
        assert_eq!(
            import_events(&f.repo, &f.root.path().join("prime"))?,
            [expected, "imported"]
        );
        assert_eq!(crate::maintenance::verify(&mut store::open(&f.repo)?)?.0, 2);
    }
    Ok(())
}

#[test]
fn checkpoint_rejects_mixed_deleted_or_unrecognized_history() -> Result<()> {
    let f = fixture()?;
    let source = f.root.path().join("prime");
    let state = f.repo.with_extension("prime-import-state");
    import_events(&f.repo, &source)?;
    let saved = fs::read(&state)?;
    fs::remove_file(&state)?;
    assert!(
        import_events(&f.repo, &source)
            .unwrap_err()
            .to_string()
            .contains("no import checkpoint")
    );
    fs::write(&state, b"corrupt")?;
    assert!(import_events(&f.repo, &source).is_err());
    fs::write(&state, &saved)?;
    let repo = f.repo.canonicalize()?;
    let mut db = store::open(&repo)?;
    assert!(checkpoint::Progress::open(&db, &repo, [42; 32], 2).is_err());
    let other = f.root.path().join("other");
    store::init(&other)?;
    fs::write(other.with_extension("prime-import-state"), saved)?;
    assert!(import_events(&other, &source).is_err());
    // 即使保留编号、类型和有效封签，内容不同的已发布历史也不是原导入前缀。
    let s = store::snapshot_info(&db, 1)?;
    let tx = db.transaction()?;
    let m = store::SnapshotMetadata::new(store::SnapshotKind::Imported, "changed")?;
    tx.execute(
        "UPDATE snapshots SET note=?,metadata_seal=? WHERE id=1",
        params![m.note, store::metadata_seal(s.id, s.created, &s.root, &m)],
    )?;
    assert!(checkpoint::Progress::open(&tx, &repo, f.fingerprint, 2).is_err());
    tx.rollback()?;
    crate::maintenance::delete(&mut db, 1, 1)?;
    assert!(checkpoint::Progress::open(&db, &repo, f.fingerprint, 2).is_err());
    crate::maintenance::delete(&mut db, 2, 2)?;
    fs::remove_file(&state)?;
    assert!(checkpoint::Progress::open(&db, &repo, f.fingerprint, 2).is_err());
    // 外部状态被丢弃不妨碍普通原生备份；同样不能把任务接到普通快照之后。
    assert_eq!(backup::run(&mut db, &repo, &source, Options::default())?, 3);
    assert!(import_events(&repo, &source).is_err());
    Ok(())
}

#[test]
fn failed_backup_does_not_publish_partial_snapshot_or_cache() -> Result<()> {
    let fixture = fixture()?;
    fs::remove_file(&fixture.pack_two)?;
    let source = fixture.root.path().join("prime");
    let mut db = store::open(&fixture.repo)?;
    let result = run(
        &mut db,
        &fixture.repo,
        &source,
        fixture.fingerprint,
        Options::default(),
        crate::resources::WorkerBudget::new(None, None)?,
        |_| Ok(()),
    );
    assert!(result.is_err());
    assert_eq!(
        db.query_row("SELECT count(*) FROM snapshots", [], |row| row
            .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM temp.pb_files", [], |row| row
            .get::<_, i64>(0))?,
        2
    );
    Ok(())
}
