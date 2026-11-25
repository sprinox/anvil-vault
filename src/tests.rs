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
