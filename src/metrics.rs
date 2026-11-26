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
    SOURCE_BYTES,
    SOURCE_READ_HASH_US,
    PARENT_READ_US,
    PARENT_DECODE_US,
    SCORE_US,
    EXACT_RECIPE_US,
    OUTER_ENCODE_US,
    SQL_INSERT_US,
    STRICT_VERIFY_US,
    COMMIT_US,
    LOCK_US,
    FALLBACK_BYTES,
    PARENT_REJECTS,
    PARENT_REJECT_BYTES
);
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
