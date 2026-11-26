//! Resource estimates for Prime imports and their final verification.
use crate::codec::Options;
use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy)]
pub struct ImportResources {
    pub cores: usize,
    pub cache_bytes: usize,
    pub memory_mib: Option<usize>,
}

impl ImportResources {
    pub fn new(memory_mib: Option<usize>, cache_mib: Option<usize>) -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let cache_mib = cache_mib.unwrap_or_else(|| memory_mib.unwrap_or(0) / 4);
        if let Some(total) = memory_mib {
            ensure!(total >= 256, "--memory-mib must be at least 256");
            ensure!(
                cache_mib <= total - 128,
                "leave at least 128 MiB for workers after --mca-cache-mib"
            );
            total
                .checked_mul(1 << 20)
                .context("memory budget too large")?;
        }
        Ok(Self {
            cores,
            cache_bytes: cache_mib
                .checked_mul(1 << 20)
                .context("MCA cache too large")?,
            memory_mib,
        })
    }

    fn workers(&self, per_worker_mib: usize) -> usize {
        self.memory_mib.map_or(self.cores, |mib| {
            let work = mib - (self.cache_bytes >> 20);
            self.cores
                .min((work.saturating_sub(96) / per_worker_mib).max(1))
        })
    }

    pub fn import_options(&self, cfg: Options, bytes: u64) -> Options {
        let mut fitted = cfg.fit(bytes);
        // fit also selects the on-disk representation for small worlds. Only change scheduling.
        fitted.workers = self.workers(32);
        if fitted.region_workers > 0 {
            fitted.region_workers = self.workers(256);
            fitted.recipe_workers = self.workers(256);
        }
        fitted
    }

    pub fn verify_workers(&self) -> usize {
        self.workers(192)
    }
    pub fn verify_cache(&self) -> usize {
        self.memory_mib.map_or_else(
            || (self.cores * (16 << 20)).max(64 << 20),
            |_| self.cache_bytes,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changing_worker_budget_preserves_encoding_policy() -> Result<()> {
        let mut plan = ImportResources::new(Some(4096), None)?;
        plan.cores = 24;
        assert_eq!(plan.cache_bytes, 1024 << 20);
        let cfg = Options::default();
        for size in [0, 20 << 20, 423 << 20, 2 << 30] {
            let native = cfg.fit(size);
            let parallel = plan.import_options(cfg, size);
            assert_eq!(native.region_workers == 0, parallel.region_workers == 0);
            assert!(native.mode == parallel.mode && native.mca == parallel.mca);
        }
        assert_eq!(plan.import_options(cfg, 423 << 20).region_workers, 11);
        assert!(ImportResources::new(Some(256), Some(255)).is_err());
        assert!(ImportResources::new(Some(0), None).is_err());
        assert!(ImportResources::new(None, Some(usize::MAX)).is_err());
        Ok(())
    }
}
