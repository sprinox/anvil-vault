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
