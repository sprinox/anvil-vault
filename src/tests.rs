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
fn encoder_knobs_validate_and_frames_decode_without_settings() -> Result<()> {
    for (name, lo, hi) in [
        ("zstd_level", 1, 19),
        ("zstd_region_level", 1, 19),
        ("lzma2_preset", 0, 9),
        ("lzma2_region_preset", 0, 9),
    ] {
        for n in [lo, hi] {
            let cfg = Options::parse(&format!("{name}={n}"))?;
            let value = match name {
                "zstd_level" => cfg.zstd_level,
                "zstd_region_level" => cfg.zstd_region_level,
                "lzma2_preset" => cfg.lzma2_preset as i32,
                "lzma2_region_preset" => cfg.lzma2_region_preset as i32,
                _ => unreachable!(),
            };
            assert_eq!(value, n);
        }
        for n in [(lo - 1).to_string(), (hi + 1).to_string(), "fast".into()] {
            assert!(
                Options::parse(&format!("{name}={n}")).is_err(),
                "{name}={n}"
            );
        }
    }
    let d = Options::parse("")?;
    assert_eq!(
        (
            d.zstd_level,
            d.zstd_region_level,
            d.lzma2_preset,
            d.lzma2_region_preset
        ),
        (16, 16, 5, 5)
    );
    let a = sample_region(0)?;
    let b = sample_region(1)?;
    for mode in ["lzma2", "zstd"] {
        for limits in [
            "zstd_level=1\nzstd_region_level=1\nlzma2_preset=0\nlzma2_region_preset=0",
            "zstd_level=19\nzstd_region_level=19\nlzma2_preset=9\nlzma2_region_preset=9",
        ] {
            let cfg = Options::parse(&format!("compression={mode}\n{limits}"))?;
            let block = Frame::encode(&a, false, cfg)?;
            assert_eq!(block.decode(a.len())?, a);
            let full = Frame::region(&a, cfg, None)?;
            assert_eq!(full.decode(a.len())?, a);
            let delta = Frame::region(&b, cfg, Some(([1; 32], &a)))?;
            assert!(delta.base()?.is_some());
            assert_eq!(delta.apply_delta(&a, b.len())?, b);
            let patch = Frame::encode_with_base(&b, true, cfg, Some(([1; 32], a.clone())))?;
            assert_eq!(patch.tag, 8);
            assert_eq!(patch.apply_delta(&a, b.len())?, b);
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
fn concurrent_region_verification_and_restore_fail_closed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let cfg = Options::default();
    let mut names = Vec::new();
    let tx = db.transaction()?;
    for rev in 0..5 {
        let bytes = sample_region(rev)?;
        let key = store::digest(tree::DATA, &bytes);
        store::insert(
            &tx,
            key,
            tree::DATA,
            bytes.len(),
            Frame::region(&bytes, cfg, None)?,
        )?;
        names.push((format!("r{rev}.mca"), key, bytes));
    }
    let mut dir = tree::Builder::new(tree::DIR, cfg);
    for (name, key, _) in &names {
        dir.push(&tx, Some(name), *key)?;
    }
    let root = dir.finish(&tx)?;
    // 写事务尚未提交；从其他 SQLite 连接取帧会漏掉这组对象。
    assert_eq!(maintenance::strict_root(&tx, root, 0, 2)?, 6);
    let good = store::publish(&tx, root)?;
    volume::commit(tx)?;
    let world = tmp.path().join("world");
    restore::run(&mut db, &repo, good, &world)?;
    let tx = db.transaction()?;
    // 帧封签合法，原文散列却与对象键不符；即使其他区域已写入暂存也不得发布。
    let wrong = store::digest(tree::DATA, b"not a region");
    let raw = &names[0].2;
    store::insert(
        &tx,
        wrong,
        tree::DATA,
        raw.len(),
        Frame::region(raw, cfg, None)?,
    )?;
    let mut dir = tree::Builder::new(tree::DIR, cfg);
    for (name, key, _) in &names {
        dir.push(&tx, Some(name), *key)?;
    }
    dir.push(&tx, Some("z-bad.mca"), wrong)?;
    let bad_root = dir.finish(&tx)?;
    // 直接写入损坏的测试快照，同时覆盖读取既存坏库的恢复路径。
    let bad = store::publish(&tx, bad_root)?;
    volume::commit(tx)?;
    let tx = db.transaction()?;
    let err = maintenance::strict_root(&tx, bad_root, 0, 2).unwrap_err();
    assert!(format!("{err:#}").contains("object checksum mismatch"));
    tx.rollback()?;
    let out = tmp.path().join("broken");
    let err = restore::restore(&mut db, &repo, bad, &out, true).unwrap_err();
    assert!(format!("{err:#}").contains("object checksum mismatch"));
    assert!(!out.exists());
    assert_eq!(tmp.path().read_dir()?.count(), 2); // 只余原有仓库及正确恢复的 world。
    for (name, _, bytes) in names {
        assert_eq!(fs::read(world.join(name))?, bytes);
    }
    Ok(())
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
fn rolling_region_window_matches_batch_encoding_with_interleaved_blocks() -> Result<()> {
    fn frames(window: usize, rolling: bool, grow: bool) -> Result<Vec<(store::Key, i64, Vec<u8>)>> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        store::init(&repo)?;
        let mut db = store::open(&repo)?;
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TEMP TABLE prior(pos INTEGER PRIMARY KEY,key BLOB)")?;
        let cfg = Options {
            region_workers: window,
            recipe_workers: window,
            ..Options::default()
        };
        std::thread::scope(|scope| -> Result<()> {
            let mut q = backup::RegionQueue::new(scope, cfg, None, None);
            // 普通文件和完整区域共享 DATA 键。覆盖批中、跨批、重复键以及损坏 MCA 回退。
            for (ext, rev) in [
                ("mca", 0),
                ("dat", 0),
                ("mca", 1),
                ("mca", 0),
                ("mca", 2),
                ("dat", 2),
                ("mca", 3),
                ("mca", 4),
                ("mca", 5),
                ("mca", 6),
                ("bad.mca", 7),
                ("dat", 6),
                ("mca", 8),
            ] {
                if grow && (ext, rev) == ("mca", 2) {
                    q.widen_region_window(6);
                }
                let path = std::path::Path::new(if ext == "dat" { "copy.bin" } else { "r.mca" });
                let mut raw = sample_region(rev)?;
                if ext == "dat" {
                    let key = store::digest(tree::DATA, &raw);
                    assert_eq!(
                        backup::blocks(&tx, &raw[..], path, ext, raw.len() as u64, &mut q)?,
                        key
                    );
                } else {
                    if ext == "bad.mca" {
                        raw[..4].fill(255);
                    }
                    let key = store::digest(tree::DATA, &raw);
                    assert_eq!(backup::region_bytes(&tx, raw, path, ext, &mut q)?, key);
                }
                if rolling {
                    q.make_room(&tx)?;
                    q.assert_bounded();
                } else if q.len() == window {
                    q.flush(&tx)?;
                }
                if !rolling {
                    assert!(q.len() < window);
                }
            }
            q.flush(&tx)
        })?;
        let rows = tx
            .prepare("SELECT key,codec,seal FROM objects JOIN frames USING(id) ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 9);
        Ok(rows)
    }
    for window in [1, 3] {
        let batch = frames(window, false, false)?;
        assert_eq!(frames(window, true, false)?, batch);
        assert_eq!(frames(window, true, true)?, batch);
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
            cfg.lzma2_region_preset = u32::from(rev % 10);
        } else {
            cfg.zstd_region_level = i32::from(rev % 19) + 1;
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
        assert_eq!(maintenance::strict_root(&tx, root, 64 << 20, 2)?, 3);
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
        assert!(maintenance::strict_root(&tx, root, 64 << 20, 2).is_err());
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
        assert_eq!(maintenance::strict_root(&tx, root, 0, 2)?, 2);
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
    crate::volume::commit(tx)?;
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

#[test]
fn native_time_pages_share_latest_order_and_hide_protection() -> Result<()> {
    use store::{SnapshotKind::*, SnapshotMetadata};
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    let tx = db.transaction()?;
    let root = store::put_page(&tx, tree::DIR, &[], Options::default())?;
    for i in 1..=15 {
        let (created, kind) = match i {
            1 => (111, Imported),
            15 => (200, RollbackProtection),
            3 => (50, Automatic),
            _ => (100, Manual),
        };
        store::publish_at_with_metadata(&tx, root, created, &SnapshotMetadata::new(kind, "备注")?)?;
    }
    crate::volume::commit(tx)?;
    maintenance::delete(&mut db, 5, 5)?;
    let mut page = |n, all| -> Result<(i64, Vec<i64>)> {
        let text = maintenance::timeline(&mut db, n, all, false)?;
        let mut it = text.lines();
        let total = it.next().unwrap().parse()?;
        let ids = it
            .map(|line| line.split('\t').next().unwrap().parse())
            .collect::<Result<_, _>>()?;
        Ok((total, ids))
    };
    assert_eq!(
        page(1, false)?,
        (13, vec![1, 14, 13, 12, 11, 10, 9, 8, 7, 6])
    );
    assert_eq!(page(2, false)?, (13, vec![4, 2, 3]));
    assert_eq!(page(3, false)?, (13, vec![]));
    assert_eq!(page(1, true)?.1[0], 15);
    assert!(page(i64::MAX, false).is_err());
    Ok(())
}

#[test]
fn timeline_counts_logical_files_and_repeated_blocks_per_path() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let world = tmp.path().join("world");
    fs::create_dir_all(world.join("empty-dir"))?;
    fs::create_dir_all(world.join("sub"))?;
    let data = vec![42; codec::BLOCK * 2 + 11];
    fs::write(world.join("big"), &data)?;
    fs::write(world.join("sub/copy"), &data)?;
    fs::write(world.join("empty"), [])?;
    store::init(&repo)?;
    let mut db = store::open(&repo)?;
    for _ in 0..2 {
        backup::run(&mut db, &repo, &world, Options::default())?;
    }
    let list = maintenance::timeline(&mut db, 1, true, true)?;
    let mut rows = list.lines();
    assert_eq!(rows.next(), Some("2"));
    for id in [2, 1] {
        let info = store::snapshot_info(&db, id)?;
        let basic = info.record();
        assert_eq!(basic.split('\t').count(), 4);
        let full = format!("{basic}\t3\t{}", data.len() * 2);
        assert_eq!(maintenance::snapshot_details(&db, info)?, full);
        assert_eq!(rows.next(), Some(full.as_str()));
    }
    assert_eq!(rows.next(), None);
    Ok(())
}
