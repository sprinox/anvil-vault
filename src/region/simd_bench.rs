//! Reusable timing probe. Load fixtures outside the timed loop; verify the actual frame afterwards.
use super::*;
use crate::codec::{Frame, Options};
use std::{env, fs, hint::black_box, time::Instant};

#[test]
#[ignore = "set AV_BENCH_BASE and AV_BENCH_NEXT to two revisions of one MCA"]
fn mca_frame() -> Result<()> {
    let (base, new) = match (env::var_os("AV_BENCH_BASE"), env::var_os("AV_BENCH_NEXT")) {
        (Some(b), Some(n)) => (b, n),
        (None, None) => {
            eprintln!("MCA timing skipped: set AV_BENCH_BASE and AV_BENCH_NEXT");
            return Ok(());
        }
        _ => anyhow::bail!("set both AV_BENCH_BASE and AV_BENCH_NEXT"),
    };
    let (base, new) = (fs::read(base)?, fs::read(new)?);
    let cfg = Options {
        recipe_workers: 1,
        ..Options::default()
    };
    let encode = || Frame::region(black_box(&new), cfg, Some(([0; 32], black_box(&base))));
    let frame = encode()?;
    let mut times = Vec::new();
    for _ in 0..9 {
        let t = Instant::now();
        let sample = encode()?;
        times.push(t.elapsed().as_micros());
        assert_eq!(
            (sample.tag, sample.inner, &sample.bytes),
            (frame.tag, frame.inner, &frame.bytes)
        );
    }
    times.sort_unstable();
    println!(
        "mca_us={times:?} tag={} inner={} bytes={} blake3={}",
        frame.tag,
        frame.inner,
        frame.bytes.len(),
        blake3::hash(&frame.bytes)
    );
    let decoded = if frame.base()?.is_some() {
        frame.apply_delta(&base, new.len())?
    } else {
        frame.decode(new.len())?
    };
    assert_eq!(decoded, new);
    Ok(())
}

#[test]
#[ignore = "microbenchmark: run in release mode, with --nocapture"]
fn scan_kernels() {
    fn scalar(a: &[u8], b: &[u8]) -> usize {
        a.iter().zip(b).take_while(|(x, y)| x == y).count()
    }
    fn measure(f: fn(&[u8], &[u8]) -> usize, a: &[u8], b: &[u8], reps: usize) -> f64 {
        let start = Instant::now();
        for _ in 0..reps {
            black_box(f(black_box(a), black_box(b)));
        }
        start.elapsed().as_secs_f64() * 1e9 / reps as f64
    }
    #[cfg(target_arch = "x86_64")]
    println!("avx2={}", std::is_x86_feature_detected!("avx2"));
    let a = vec![17u8; 65536];
    let mut b = a.clone();
    for (name, pos, reps) in [("late", 65535, 3000), ("early", 0, 2_000_000)] {
        b[pos] ^= 1;
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for i in 0..7 {
            if i % 2 == 0 {
                old.push(measure(scalar, &a, &b, reps));
            }
            new.push(measure(byte_scan::prefix, &a, &b, reps));
            if i % 2 != 0 {
                old.push(measure(scalar, &a, &b, reps));
            }
        }
        old.sort_by(f64::total_cmp);
        new.sort_by(f64::total_cmp);
        println!(
            "{name}: scalar={:.2} ns dispatched={:.2} ns",
            old[3], new[3]
        );
        b[pos] ^= 1;
    }
}

/// 每行一个 MCA 路径。每个文件按槽号等距抽最多 16 个活跃槽，计时前已读入内存。
#[test]
#[ignore = "set AV_BENCH_MCA_LIST to a UTF-8 list of region paths"]
fn zlib_recipes() -> Result<()> {
    let Some(list) = env::var_os("AV_BENCH_MCA_LIST") else {
        eprintln!("zlib timing skipped: set AV_BENCH_MCA_LIST");
        return Ok(());
    };
    let mut samples = Vec::new();
    let mut empty_files = 0;
    let mut types = std::collections::BTreeMap::new();
    for path in fs::read_to_string(list)?.lines() {
        let file = fs::read(path)?;
        if file.is_empty() {
            empty_files += 1;
            continue;
        }
        let region =
            AnvilInput::new(&file).with_context(|| format!("invalid benchmark MCA: {path}"))?;
        let slots: Vec<_> = (0..1024).filter_map(|s| region.payload(s)).collect();
        let count = slots.len().min(16);
        for i in 0..count {
            let (kind, payload) = slots[i * slots.len() / count];
            *types.entry(kind).or_insert(0) += 1;
            if kind == 2 {
                samples.push(payload.to_vec());
            }
        }
    }
    ensure!(!samples.is_empty(), "no zlib samples");
    for _ in 0..5 {
        let mut hits = [0usize; 10];
        let t = Instant::now();
        for payload in &samples {
            if let Some((level, raw)) = exact_recipe(black_box(payload)) {
                hits[level as usize] += 1;
                black_box(raw);
            }
        }
        println!(
            "zlib_us={} codecs={types:?} hits={hits:?} empty_files={empty_files}",
            t.elapsed().as_micros()
        );
    }
    Ok(())
}

#[test]
#[ignore = "set AV_BENCH_MCA_LIST to independent MCA files of at most 32 KiB"]
fn small_region_frames() -> Result<()> {
    let Some(list) = env::var_os("AV_BENCH_MCA_LIST") else {
        eprintln!("small MCA timing skipped: set AV_BENCH_MCA_LIST");
        return Ok(());
    };
    let paths = fs::read_to_string(list)?;
    let cfg = Options::default();
    let mut sums = std::collections::BTreeMap::new();
    for path in paths.lines() {
        let file = fs::read(path)?;
        ensure!((8192..=32768).contains(&file.len()));
        let slots = Region::ranges(&file)
            .context("invalid layout")?
            .into_iter()
            .flatten()
            .count();
        let wire = pack(&file, None, cfg.recipe_workers)?;
        let baseline = zstd::bulk::compress(&wire, cfg.zstd_region_level)?;
        ensure!(
            baseline.len() < file.len(),
            "baseline used literal fallback"
        );
        let frame = Frame::region(&file, cfg, None)?;
        let stats = sums.entry(slots.min(2)).or_insert([0usize; 4]);
        for (s, v) in stats.iter_mut().zip([
            1,
            usize::from(frame.bytes.len() < baseline.len()),
            baseline.len(),
            frame.bytes.len(),
        ]) {
            *s += v;
        }
        assert!(frame.bytes.len() <= baseline.len());
        assert_eq!(frame.decode(file.len())?, file);
    }
    println!("small frames [files, smaller frames, baseline bytes, selected bytes]: {sums:?}");
    Ok(())
}
