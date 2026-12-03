//! Optional per-process counters. Worker durations overlap and are not wall time.
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ANVIL_STATS").is_some_and(|v| v == "1"))
}
macro_rules! counters {
    ($($name:ident),*) => {
        $(pub static $name: AtomicU64 = AtomicU64::new(0);)*
        pub fn report() {
            $(eprint!(" {}={}", stringify!($name).to_ascii_lowercase(), $name.load(Ordering::Relaxed));)*
            eprintln!();
        }
    };
}
counters!(
    SCAN_US,
    PB_FILESET_US,
    PB_INPUT_US,
    REGION_WAIT_US,
    REGION_FULL_WAIT_US,
    REGION_HEAD_BLOCKED_US,
    REGION_LOOKAHEADS,
    SCORE_REPEAT_SKIPS,
    PACK_WRITE_US,
    SOURCE_RECHECK_US,
    LIVE_CAPTURE_US,
    SOURCE_BYTES,
    SOURCE_READ_HASH_US,
    PARENT_READ_US,
    PARENT_DECODE_US,
    PARENT_CACHED_LAYERS,
    PARENT_RAM_HITS,
    SCORE_US,
    EXACT_RECIPE_US,
    OUTER_ENCODE_US,
    SQL_INSERT_US,
    STRICT_VERIFY_US,
    ROLLBACK_REUSED_REGIONS,
    ROLLBACK_REUSED_BYTES,
    RESTORE_TREE_US,
    RESTORE_ZLIB_US,
    RESTORE_REGION_WIRE_US,
    RESTORE_REGION_WRITE_US,
    RESTORE_SYNC_US,
    COMMIT_US,
    LOCK_US,
    FALLBACK_BYTES,
    PARENT_REJECTS,
    PARENT_REJECT_BYTES
);
pub static RECIPE_LANES_PEAK: AtomicU64 = AtomicU64::new(0);
pub fn add(counter: &AtomicU64, n: u64) {
    if enabled() {
        counter.fetch_add(n, Ordering::Relaxed);
    }
}
pub struct Timer(Option<Instant>, &'static AtomicU64);
pub fn time(counter: &'static AtomicU64) -> Timer {
    Timer(enabled().then(Instant::now), counter)
}
impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            self.1
                .fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
}

// Counters are sampled between snapshots, after all encoder workers have joined.
pub type ImportCounters = [(&'static str, u64); 16];
pub fn import_counters() -> Option<ImportCounters> {
    enabled().then(|| {
        [
            ("pb_fileset_us", &PB_FILESET_US),
            ("pb_input_us", &PB_INPUT_US),
            ("region_wait_us", &REGION_WAIT_US),
            ("region_full_wait_us", &REGION_FULL_WAIT_US),
            ("region_head_blocked_us", &REGION_HEAD_BLOCKED_US),
            ("region_lookaheads", &REGION_LOOKAHEADS),
            ("score_repeat_skips", &SCORE_REPEAT_SKIPS),
            ("pack_write_us", &PACK_WRITE_US),
            ("commit_us", &COMMIT_US),
            ("parent_read_us", &PARENT_READ_US),
            ("parent_decode_us", &PARENT_DECODE_US),
            ("parent_cached_layers", &PARENT_CACHED_LAYERS),
            ("parent_ram_hits", &PARENT_RAM_HITS),
            ("exact_recipe_us", &EXACT_RECIPE_US),
            ("score_us", &SCORE_US),
            ("outer_encode_us", &OUTER_ENCODE_US),
        ]
        .map(|(name, counter)| (name, counter.load(Ordering::Relaxed)))
    })
}

// 在单个后台任务前后采样，避免把预热或上一版的工作线程耗时计入本次。
pub fn online_sample() -> Option<[u64; 7]> {
    enabled().then(|| {
        [
            &LIVE_CAPTURE_US,
            &REGION_WAIT_US,
            &EXACT_RECIPE_US,
            &OUTER_ENCODE_US,
            &SCORE_US,
            &COMMIT_US,
            &REGION_LOOKAHEADS,
        ]
        .map(|counter| counter.load(Ordering::Relaxed))
    })
}
