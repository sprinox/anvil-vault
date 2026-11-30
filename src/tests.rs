use super::*;
use crate::codec::{CompressionMode, Frame, Options};
use anyhow::ensure;
use std::time::Instant;

#[test]
#[ignore = "10,001 real synchronous backup transactions on disk"]
fn long_history() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("world");
    let repo = temp.path().join("repo");
    fs::create_dir(&src)?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let start = Instant::now();
    for n in 1..=10001i64 {
        if n % 100 == 1 {
            fs::write(src.join("level.dat"), n.to_le_bytes())?;
        }
        ensure!(backup::run(&mut db, &repo, &src, Options::default())? == n);
    }
    let add = start.elapsed();
    let bytes = fs::metadata(repo.join("vault.db"))?.len();
    let verify = maintenance::verify(&mut db)?;
    let del = Instant::now();
    assert_eq!(maintenance::delete(&mut db, 2, 10000)?, 9999);
    let deleted = del.elapsed();
    for n in [1i64, 10001] {
        let out = temp.path().join(n.to_string());
        restore::run(&mut db, &repo, n, &out)?;
        assert_eq!(fs::read(out.join("level.dat"))?, n.to_le_bytes());
    }
    assert_eq!(maintenance::verify(&mut db)?.0, 2);
    println!("history={verify:?} bytes={bytes} backup={add:?} delete={deleted:?}");
    Ok(())
}
#[test]
fn codecs_and_sector_residue() -> Result<()> {
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;
    let mut raw = vec![0; codec::BLOCK];
    let mut z = ZlibEncoder::new(Vec::new(), Compression::new(6));
    z.write_all(&vec![31; 8192])?;
    let payload = z.finish()?;
    for sector in [2, 8, 17] {
        let p = 4096 * sector;
        raw[p..p + 4].copy_from_slice(&(1 + payload.len() as u32).to_be_bytes());
        raw[p + 4] = 2;
        raw[p + 5..p + 5 + payload.len()].copy_from_slice(&payload);
        raw[p + 900] = 91;
    }
    for mode in [
        CompressionMode::Zstd,
        CompressionMode::Lzma2,
        CompressionMode::Store,
    ] {
        for mca in [true, false] {
            let frame = Frame::encode(
                &raw,
                mca,
                Options {
                    mode,
                    ..Options::default()
                },
            )?;
            if mca && mode != CompressionMode::Store {
                assert!(frame.tag >= 4);
            }
            assert_eq!(frame.decode(raw.len())?, raw);
        }
    }
    Ok(())
}
#[test]
fn pages_dedup_delete_and_corruption() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("world");
    let repo = tmp.path().join("repo");
    fs::create_dir(&src)?;
    fs::create_dir(src.join("empty"))?;
    for n in 0..300 {
        fs::write(src.join(format!("p{n}")), [n as u8])?;
    }
    let long = src.join("a.mca");
    fs::write(&long, vec![55; codec::BLOCK * 129 + 3])?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    for _ in 0..2 {
        backup::run(&mut db, &repo, &src, Options::default())?;
    }
    fs::remove_file(&long)?;
    backup::run(&mut db, &repo, &src, Options::default())?;
    assert!(restore::run(&mut db, &repo, 1, &src).is_err());
    assert!(backup::run(&mut db, &repo, tmp.path(), Options::default()).is_err());
    assert_eq!(maintenance::delete(&mut db, 1, 1)?, 1);
    assert_eq!(maintenance::verify(&mut db)?.0, 2);
    let out = tmp.path().join("out");
    restore::run(&mut db, &repo, 2, &out)?;
    assert_eq!(
        fs::read(out.join("a.mca"))?,
        vec![55; codec::BLOCK * 129 + 3]
    );
    assert!(out.join("empty").is_dir());
    maintenance::delete(&mut db, 2, 2)?;
    db.execute_batch("VACUUM")?;
    maintenance::verify(&mut db)?;
    db.execute("UPDATE frames SET seal=zeroblob(32) WHERE id=(SELECT objects.id FROM objects JOIN snapshots ON objects.key=snapshots.root WHERE snapshots.id=3)",[])?;
    assert!(maintenance::verify(&mut db).is_err());
    let broken = tmp.path().join("broken");
    assert!(restore::run(&mut db, &repo, 3, &broken).is_err());
    assert!(!broken.exists());
    Ok(())
}

#[test]
fn prime_history_import_preserves_time_and_resumes_without_duplicates() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("repo");
    let source = temp.path().join("extracted");
    fs::create_dir(&source)?;
    fs::write(source.join("level.dat"), b"first")?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let fingerprint = [41; 32];
    let origin = source.canonicalize()?.to_string_lossy().into_owned();

    let first = backup::import_prime_backup(
        &mut db,
        &repo,
        &source,
        Options {
            strict: true,
            ..Options::default()
        },
        backup::PrimeImport {
            source: &origin,
            fingerprint,
            source_id: 3,
            source_created: 1_700_000_001,
        },
    )?;
    assert_eq!(first, 1);
    assert_eq!(
        store::prime_import_status(&db, &origin, &fingerprint, 3, 1_700_000_001)?,
        Some(first)
    );

    fs::write(source.join("level.dat"), b"second")?;
    let second = backup::import_prime_backup(
        &mut db,
        &repo,
        &source,
        Options {
            strict: true,
            ..Options::default()
        },
        backup::PrimeImport {
            source: &origin,
            fingerprint,
            source_id: 11,
            source_created: 1_600_000_002,
        },
    )?;
    assert_eq!(second, 2);
    assert_eq!(
        backup::import_prime_backup(
            &mut db,
            &repo,
            &source,
            Options {
                strict: true,
                ..Options::default()
            },
            backup::PrimeImport {
                source: &origin,
                fingerprint,
                source_id: 11,
                source_created: 1_600_000_002,
            },
        )?,
        second
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM snapshots", [], |r| r.get::<_, i64>(0))?,
        2
    );
    assert_eq!(
        db.query_row("SELECT created FROM snapshots WHERE id=1", [], |r| r
            .get::<_, i64>(0))?,
        1_700_000_001
    );
    assert_eq!(
        db.query_row("SELECT created FROM snapshots WHERE id=2", [], |r| r
            .get::<_, i64>(0))?,
        1_600_000_002
    );
    assert_eq!(db.query_row("SELECT group_concat(source_id, ',') FROM (SELECT source_id FROM prime_imports ORDER BY source_id)", [], |r| r.get::<_, String>(0))?, "3,11");
    assert!(
        backup::import_prime_backup(
            &mut db,
            &repo,
            &source,
            Options::default(),
            backup::PrimeImport {
                source: &origin,
                fingerprint: [42; 32],
                source_id: 12,
                source_created: 1_600_000_003,
            },
        )
        .is_err()
    );

    assert_eq!(maintenance::delete(&mut db, first, first)?, 1);
    assert!(store::prime_import_status(&db, &origin, &fingerprint, 3, 1_700_000_001).is_err());
    assert_eq!(maintenance::verify(&mut db)?.0, 1);
    Ok(())
}

#[test]
fn anchors_survive_deleted_snapshots_and_full_disk() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("world");
    let repo = temp.path().join("repo");
    fs::create_dir(&src)?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let mut state = 117u32;
    let block: Vec<u8> = (0..codec::BLOCK)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut data = block.repeat(32);
    let path = src.join("r.mca");
    for i in 0..4 {
        data[i] += 1;
        fs::write(&path, &data)?;
        backup::run(&mut db, &repo, &src, Options::default())?;
    }
    assert!(
        db.query_one("SELECT count(*) FROM frames WHERE codec=8", [], |r| r
            .get::<_, i64>(0))?
            >= 3
    );
    maintenance::delete(&mut db, 1, 3)?;
    maintenance::verify(&mut db)?;
    let pages: i64 = db.query_one("PRAGMA page_count", [], |r| r.get(0))?;
    db.pragma_update(None, "max_page_count", pages)?;
    for byte in &mut data {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = state as u8;
    }
    fs::write(&path, &data)?;
    // The index now stores only locations. Force index growth with distinct
    // small objects instead of increasing the payload length.
    for n in 0..400 {
        fs::write(src.join(format!("tiny-{n}")), n.to_string())?;
    }
    let failure = backup::run(&mut db, &repo, &src, Options::default()).unwrap_err();
    assert!(format!("{failure:#}").contains("full"));
    drop(db);
    let mut db = store::open(&repo)?;
    assert_eq!(maintenance::verify(&mut db)?.0, 1);
    let out = temp.path().join("out");
    restore::run(&mut db, &repo, 4, &out)?;
    let mut original = block.repeat(32);
    for b in &mut original[..4] {
        *b += 1;
    }
    assert_eq!(fs::read(out.join("r.mca"))?, original);
    Ok(())
}

fn sample_region(rev: u8) -> Result<Vec<u8>> {
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;
    let mut data = vec![0; 4 * 4096];
    let sector = 2 + usize::from(rev % 2);
    data[..4].copy_from_slice(&(((sector as u32) << 8) | 1).to_be_bytes());
    data[4096] = rev;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(&vec![55; 4000])?;
    encoder.write_all(&[rev])?;
    let payload = encoder.finish()?;
    let p = sector * 4096;
    data[p..p + 4].copy_from_slice(&(1 + payload.len() as u32).to_be_bytes());
    data[p + 4] = 2;
    data[p + 5..p + 5 + payload.len()].copy_from_slice(&payload);
    data[p + 4000] = rev;
    Ok(data)
}

#[test]
fn region_queue_keeps_duplicate_keys_and_write_order_until_flush() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let tx = db.transaction()?;
    let cfg = Options {
        region_workers: 3,
        recipe_workers: 3,
        ..Options::default()
    };
    let mut ordered = Vec::new();
    std::thread::scope(|scope| -> Result<()> {
        let mut q = backup::RegionQueue::new(scope, cfg, None, None);
        for rev in [0, 1, 0, 1, 2] {
            let raw = sample_region(rev)?;
            let key =
                backup::region_bytes(&tx, raw, std::path::Path::new("r.mca"), "r.mca", &mut q)?;
            if !ordered.contains(&key) {
                ordered.push(key);
            }
            assert_eq!(q.len(), ordered.len());
            assert!(!store::exists(&tx, &key)?);
        }
        q.flush(&tx)?;
        assert_eq!(q.len(), 0);
        Ok(())
    })?;
    let stored = tx
        .prepare("SELECT key FROM objects ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<store::Key>>>()?;
    assert_eq!(stored, ordered);
    for (rev, key) in stored.iter().enumerate() {
        assert_eq!(store::load(&tx, key)?.1, sample_region(rev as u8)?);
    }
    Ok(())
}

#[test]
fn region_chains_roll_over_and_survive_gc() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let mut previous = None;
    for rev in 0..=(store::MAX_REGION_DELTAS as u8 + 2) {
        let tx = db.transaction()?;
        let raw = sample_region(rev)?;
        let key = store::digest(tree::DATA, &raw);
        let mut cfg = Options::default();
        if rev % 2 == 1 {
            cfg.mode = CompressionMode::Lzma2;
        }
        let base = previous
            .map(|k| -> Result<_> {
                let job = store::DecodeJob::read(&tx, k)?;
                Ok(if job.can_extend() {
                    Some((k, job.decode()?.1))
                } else {
                    None
                })
            })
            .transpose()?
            .flatten();
        let frame = Frame::region(&raw, cfg, base.as_ref().map(|(k, b)| (*k, b.as_slice())))?;
        assert_eq!(
            frame.base()?.is_none(),
            rev == 0 || rev as usize == store::MAX_REGION_DELTAS + 1
        );
        store::insert(&tx, key, tree::DATA, raw.len(), frame)?;
        let mut root = tree::Builder::new(tree::DIR, cfg);
        root.push(&tx, Some("sample.mca"), key)?;
        store::publish(&tx, root.finish(&tx)?)?;
        volume::commit(tx)?;
        previous = Some(key);
    }
    let last = store::MAX_REGION_DELTAS as i64 + 3;
    {
        let tx = db.transaction()?;
        let root = store::snapshot(&tx, 2)?;
        assert_eq!(maintenance::strict_root(&tx, root, 64 << 20)?, 3);
        let base = store::digest(tree::DATA, &sample_region(0)?);
        let tip = store::digest(tree::DATA, &sample_region(1)?);
        let mut cache = store::AuditDecoder::new(1 << 20);
        cache.load(&tx, base, true)?;
        assert_eq!(*cache.load(&tx, tip, false)?.1, sample_region(1)?);
        assert_eq!(cache.saved_layers, 1);
        assert!((sample_region(0)?.len()..=1 << 20).contains(&cache.peak_used));
        tx.execute(
            "UPDATE frames SET seal=zeroblob(32) WHERE id=(SELECT id FROM objects WHERE key=?)",
            [base],
        )?;
        assert!(maintenance::strict_root(&tx, root, 64 << 20).is_err());
        tx.rollback()?;
    }
    maintenance::delete(&mut db, 1, 1)?;
    maintenance::delete(&mut db, 3, last - 1)?;
    assert_eq!(maintenance::verify(&mut db)?.0, 2);
    for id in [2, last] {
        let out = tmp.path().join(id.to_string());
        restore::run(&mut db, &repo, id, &out)?;
        assert_eq!(
            fs::read(out.join("sample.mca"))?,
            sample_region((id - 1) as u8)?
        );
    }
    maintenance::delete(&mut db, 2, last)?;
    assert_eq!(maintenance::verify(&mut db)?, (0, 0));
    Ok(())
}

#[test]
fn strict_refuses_unreadable_reuse_without_publishing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let world = temp.path().join("world");
    let repo = temp.path().join("repo");
    fs::create_dir(&world)?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let strict = Options {
        strict: true,
        ..Options::default()
    };
    for name in ["a", "b"] {
        fs::write(world.join(name), b"same bytes")?;
    }
    let first = backup::run(&mut db, &repo, &world, strict)?;
    let root = store::snapshot(&db, first)?;
    let key = store::digest(tree::DATA, b"same bytes");
    {
        let tx = db.transaction()?;
        assert_eq!(maintenance::strict_root(&tx, root, 0)?, 2);
        tx.commit()?;
    }
    for victim in [root, key] {
        let id: i64 = db.query_one("SELECT id FROM objects WHERE key=?", [victim], |r| r.get(0))?;
        let original_seal: store::Key =
            db.query_one("SELECT seal FROM frames WHERE id=?", [id], |r| r.get(0))?;
        db.execute("UPDATE frames SET seal=zeroblob(32) WHERE id=?", [id])?;
        assert!(backup::run(&mut db, &repo, &world, strict).is_err());
        assert!(store::snapshot(&db, first + 1).is_err());
        if victim == key {
            db.execute("DELETE FROM frames WHERE id=?", [id])?;
            assert!(backup::run(&mut db, &repo, &world, strict).is_err());
            // An unrelated healthy root can still be strictly backed up.
            fs::remove_file(world.join("a"))?;
            fs::remove_file(world.join("b"))?;
            assert_eq!(backup::run(&mut db, &repo, &world, strict)?, first + 1);
            maintenance::verify(&mut db).expect_err("history still contains the missing frame");
        } else {
            db.execute(
                "UPDATE frames SET seal=? WHERE id=?",
                rusqlite::params![original_seal, id],
            )?;
        }
    }
    Ok(())
}

#[test]
fn deletion_rolls_back_low_shared_count() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let world = temp.path().join("world");
    let repo = temp.path().join("repo");
    fs::create_dir(&world)?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    fs::write(world.join("a"), b"shared")?;
    fs::write(world.join("b"), b"shared")?;
    for n in 1..=3 {
        fs::write(world.join("version"), [n])?;
        backup::run(&mut db, &repo, &world, Options::default())?;
    }
    let key = store::digest(tree::DATA, b"shared");
    let refs: i64 = db.query_one("SELECT refs FROM objects WHERE key=?", [key], |r| r.get(0))?;
    assert_eq!(refs, 6);
    db.execute("UPDATE objects SET refs=2 WHERE key=?", [key])?;
    for (lo, hi) in [(1, 1), (1, 2)] {
        let err = maintenance::delete(&mut db, lo, hi).unwrap_err();
        assert!(err.to_string().contains("reference count mismatch"));
    }
    drop(db);
    let mut db = store::open(&repo)?;
    for n in 1..=3 {
        let out = temp.path().join(n.to_string());
        restore::run(&mut db, &repo, n, &out)?;
        assert_eq!(fs::read(out.join("a"))?, b"shared");
        assert_eq!(fs::read(out.join("b"))?, b"shared");
        assert_eq!(fs::read(out.join("version"))?, [n as u8]);
    }
    Ok(())
}

#[test]
fn strict_checks_decoded_bytes_even_when_the_frame_seal_matches() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let world = tmp.path().join("world");
    fs::create_dir(&world)?;
    fs::write(world.join("data"), b"good")?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let key = store::digest(tree::DATA, b"good");
    let cfg = Options {
        strict: true,
        ..Options::default()
    };
    let tx = db.transaction()?;
    // Simulate a previously mis-encoded object: its stored bytes authenticate but hash to another key.
    store::insert(&tx, key, tree::DATA, 4, Frame::encode(b"oops", false, cfg)?)?;
    let mut dir = tree::Builder::new(tree::DIR, cfg);
    dir.push(&tx, Some("data"), key)?;
    store::publish(&tx, dir.finish(&tx)?)?;
    tx.commit()?;
    store::stored(&db, &key)?;
    let error = backup::run(&mut db, &repo, &world, cfg).unwrap_err();
    assert!(format!("{error:#}").contains("object checksum mismatch"));
    assert!(store::snapshot(&db, 2).is_err());
    assert!(maintenance::verify(&mut db).is_err());
    Ok(())
}

#[test]
fn unchanged_size_and_timestamp_do_not_mask_changed_bytes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let world = tmp.path().join("world");
    fs::create_dir(&world)?;
    let file = world.join("data");
    fs::write(&file, b"old")?;
    let stamp = file.metadata()?.modified()?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let old = backup::run(&mut db, &repo, &world, Options::default())?;
    fs::write(&file, b"new")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&file)?
        .set_modified(stamp)?;
    assert_eq!(file.metadata()?.modified()?, stamp);
    let new = backup::run(&mut db, &repo, &world, Options::default())?;
    assert_ne!(store::snapshot(&db, old)?, store::snapshot(&db, new)?);
    for (id, expected) in [(old, b"old"), (new, b"new")] {
        let out = tmp.path().join(id.to_string());
        restore::run(&mut db, &repo, id, &out)?;
        assert_eq!(fs::read(out.join("data"))?, expected);
    }
    Ok(())
}

#[test]
fn changed_snapshot_metadata_is_rejected() -> Result<()> {
    assert!(store::SnapshotKind::parse("legacy").is_err());
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let world = tmp.path().join("world");
    fs::create_dir(&world)?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let id = backup::run(&mut db, &repo, &world, Options::default())?;
    db.execute("UPDATE snapshots SET note='changed' WHERE id=?", [id])?;
    assert!(store::snapshot_info(&db, id).is_err());
    assert!(maintenance::verify(&mut db).is_err());
    drop(db);
    assert!(store::open(&repo).is_err());
    volume::rebuild(&repo)?;
    assert_eq!(
        store::snapshot_info(&store::open(&repo)?, id)?
            .metadata
            .note,
        ""
    );
    Ok(())
}
#[test]
fn overdeep_root_fails_verify_and_rebuild_without_replacing_index() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("vault");
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let tx = db.transaction()?;
    let cfg = Options::default();
    let mut key = store::put_page(&tx, crate::tree::DIR, &[], cfg)?;
    for _ in 0..crate::tree::MAX_DIR_DEPTH {
        let mut dir = crate::tree::Builder::new(crate::tree::DIR, cfg);
        dir.push(&tx, Some("a"), key)?;
        key = dir.finish(&tx)?;
    }
    store::publish(&tx, key)?;
    // 分页边不占层；两个快照共享同一棵 128 层子树。
    let mut page = crate::tree::Builder::new(crate::tree::DIR, cfg);
    page.push(&tx, Some("one_more"), key)?;
    let leaf = page.finish(&tx)?;
    let root = store::put_page(&tx, crate::tree::DIR_INDEX, &leaf, cfg)?;
    store::publish(&tx, root)?;
    crate::volume::commit(tx)?;
    drop(db);
    let index = std::fs::read(repo.join("vault.db"))?;
    let rebuild = crate::volume::rebuild(&repo).unwrap_err();
    assert!(format!("{rebuild:#}").contains("snapshot 2 is outside the restore depth limit"));
    assert_eq!(std::fs::read(repo.join("vault.db"))?, index);
    let mut db = store::open(&repo)?;
    let error = maintenance::verify(&mut db).unwrap_err();
    assert!(format!("{error:#}").contains(
        "snapshot 2 is outside the restore depth limit: directory nesting 129 exceeds 128"
    ));
    let out = tmp.path().join("out");
    assert!(restore::run(&mut db, &repo, 2, &out).is_err() && !out.exists());
    maintenance::delete(&mut db, 2, 2)?;
    assert_eq!(maintenance::verify(&mut db)?.0, 1);
    Ok(())
}
