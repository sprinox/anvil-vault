//! CPU and memory planning shared by native backups, Prime imports and verification.
use crate::codec::Options;
use anyhow::{Context, Result, ensure};

const FIXED_MIB: usize = 96;
const AUTO_MAX_MIB: usize = 4096;
// 只限制空库首备的额外预算。大世界的基础预算和显式配置仍可调度更多线程。
const FIRST_BACKUP_SLOTS: usize = 6;

/// 首版扫描完成后取一次物理内存余量，Linux 同时考虑当前进程所在的 cgroup。
pub(crate) fn available_mib() -> Option<usize> {
    let mut system = sysinfo::System::new().ok()?;
    system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
    let bytes = system.available_memory();
    #[cfg(target_os = "linux")]
    let bytes = {
        let pid = sysinfo::get_current_pid().ok()?;
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            false,
            sysinfo::ProcessRefreshKind::nothing(),
        );
        system
            .process(pid)?
            .cgroup_limits()
            .map_or(bytes, |limit| bytes.min(limit.free_memory))
    };
    usize::try_from(bytes >> 20).ok()
}

#[derive(Clone, Copy)]
pub struct WorkerBudget {
    pub cores: usize,
    pub cache_bytes: usize,
    pub memory_mib: Option<usize>,
}

impl WorkerBudget {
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

    pub fn for_backup(cfg: Options, bytes: u64, persistent_regions: bool) -> Self {
        let default_mib = ((bytes.saturating_mul(2) >> 20).min(AUTO_MAX_MIB as u64)) as usize;
        let memory_mib = cfg.memory_mib.unwrap_or(default_mib);
        let cache_mib = if persistent_regions {
            cfg.mca_cache_mib
                .unwrap_or(memory_mib / 4)
                .min(memory_mib.saturating_sub(256))
        } else {
            0
        };
        Self {
            cores: std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(cfg.workers),
            cache_bytes: cache_mib * (1 << 20),
            memory_mib: Some(memory_mib),
        }
    }

    /// 空库首备没有历史可复用。只为实际可并行的区域扩充编码预算，父缓存仍按原计划保留。
    pub(crate) fn tune_first_regions(
        &mut self,
        slot_mib: usize,
        candidates: usize,
        available: usize,
    ) {
        let slots = candidates.min(self.cores).min(FIRST_BACKUP_SLOTS);
        let cache = self.cache_bytes >> 20;
        let target = FIXED_MIB + cache + slots * slot_mib;
        // 给 JVM 和系统留至少 1 GiB，并保留当前可用量的至少四分之一。
        let allowance = available.saturating_sub(1024.max(available / 4));
        let budget = self
            .memory_mib
            .unwrap_or(0)
            .max(target)
            .min(AUTO_MAX_MIB)
            .min(allowance);
        self.memory_mib = Some(budget);
        self.cache_bytes = cache.min(budget.saturating_sub(256)) << 20;
    }

    fn workers(&self, per_worker_mib: usize) -> usize {
        self.memory_mib.map_or(self.cores, |mib| {
            let work = mib - (self.cache_bytes >> 20);
            self.cores
                .min((work.saturating_sub(FIXED_MIB) / per_worker_mib).max(1))
        })
    }

    pub fn encoding_options(&self, mut fitted: Options) -> Options {
        // fit also selects the on-disk representation for small worlds. Only change scheduling.
        let (block, region) = fitted.encoder_slots_mib();
        fitted.workers = self.workers(block);
        if fitted.region_workers > 0 {
            fitted.region_workers = self.workers(region);
            fitted.recipe_workers = self.workers(region);
        }
        fitted
    }

    /// 恢复不依赖备份时的目录扫描。缺失或损坏的调优配置不能妨碍救援，保守退到单线程。
    pub fn restore_workers(repo: &std::path::Path) -> usize {
        let plan = || -> Result<usize> {
            let cfg = Options::parse(&std::fs::read_to_string(repo.join("vault.conf"))?)?;
            let budget = Self::new(Some(cfg.memory_mib.unwrap_or(2048)), Some(0))?;
            Ok(budget.verify_workers().min(cfg.workers).min(16))
        };
        plan().unwrap_or(1)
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
    fn backup_worker_and_cache_limits_follow_the_repository_and_mode() -> Result<()> {
        let cfg = Options::parse("workers=1\nmemory_mib=512\nmca_cache_mib=512")?;
        let daemon = WorkerBudget::for_backup(cfg, 423 << 20, true);
        assert_eq!(daemon.cache_bytes, 256 << 20);
        assert_eq!(daemon.encoding_options(cfg.fit(423 << 20)).workers, 1);
        let cli = WorkerBudget::for_backup(cfg, 423 << 20, false);
        assert_eq!(cli.cache_bytes, 0);
        assert_eq!(cli.memory_mib, Some(512));
        let auto = Options::parse("workers=auto")?;
        let default = WorkerBudget::for_backup(auto, 423 << 20, true);
        assert_eq!(
            default.cores,
            std::thread::available_parallelism().map_or(1, usize::from)
        );
        assert_eq!(default.cache_bytes, 211 << 20);
        assert_eq!(WorkerBudget::for_backup(auto, 0, true).cache_bytes, 0);
        assert!(Options::parse("memory_mib=12").is_err());
        Ok(())
    }

    #[test]
    fn first_backup_keeps_cache_small_and_leaves_host_headroom() {
        let base = WorkerBudget {
            cores: 12,
            memory_mib: Some(442),
            cache_bytes: 110 << 20,
        };
        for (regions, free, expected, slots) in [
            (100, 8192, 2126, 6),
            (4, 8192, 1486, 4),
            (12, 4096, 2126, 6),
            (12, 2048, 1024, 2),
            (12, 800, 0, 1),
        ] {
            let mut plan = base;
            plan.tune_first_regions(320, regions, free);
            assert_eq!(plan.memory_mib, Some(expected));
            assert_eq!(plan.workers(320), slots);
            assert_eq!(plan.cache_bytes >> 20, if expected == 0 { 0 } else { 110 });
        }
        let mut many_cores = WorkerBudget {
            cores: 64,
            memory_mib: Some(4096),
            ..base
        };
        many_cores.tune_first_regions(384, 100, 65536);
        assert_eq!(many_cores.memory_mib, Some(AUTO_MAX_MIB));
    }

    #[test]
    fn restore_respects_small_budgets_and_survives_missing_or_invalid_config() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let conf = repo.path().join("vault.conf");
        assert_eq!(WorkerBudget::restore_workers(repo.path()), 1);
        for text in [
            "workers=invalid",
            "workers=1",
            "workers=auto\nmemory_mib=256",
        ] {
            std::fs::write(&conf, text)?;
            assert_eq!(WorkerBudget::restore_workers(repo.path()), 1);
        }
        Ok(())
    }

    #[test]
    fn whole_region_threshold_uses_snapshot_bytes_and_respects_codec_policy() -> Result<()> {
        use crate::backup::region_eligible;
        let path = std::path::Path::new("region/r.0.0.MCA");
        let eligible =
            |cfg: Options, size, file_size| region_eligible(path, file_size, cfg.fit(size));
        let cfg = Options::default();
        let threshold = 32 << 20;
        assert!(!eligible(cfg, threshold - 1, 8192));
        assert!(eligible(cfg, threshold, 8192));
        assert!(!eligible(cfg, threshold, 8191));
        let custom = Options::parse("mca_min_world_mib=272")?;
        assert!(!eligible(custom, (272 << 20) - 1, 8192));
        assert!(eligible(custom, 272 << 20, 8192));
        let low = Options::parse("mca_min_world_mib=0")?;
        assert!(!eligible(low, (6 << 20) - 1, 8192));
        assert!(eligible(low, 6 << 20, 8192));
        for config in ["compression=store", "preprocess=off"] {
            assert!(!eligible(Options::parse(config)?, 272 << 20, 8192));
        }
        assert!(Options::parse("mca_min_world_mib=-1").is_err());
        Ok(())
    }

    #[test]
    fn changing_worker_budget_preserves_encoding_policy() -> Result<()> {
        let mut plan = WorkerBudget::new(Some(4096), None)?;
        plan.cores = 24;
        assert_eq!(plan.cache_bytes, 1024 << 20);
        let cfg = Options::default();
        for size in [0, 20 << 20, 423 << 20, 2 << 30] {
            let native = cfg.fit(size);
            let parallel = plan.encoding_options(cfg.fit(size));
            assert_eq!(native.region_workers == 0, parallel.region_workers == 0);
            assert!(native.mode == parallel.mode && native.mca == parallel.mca);
        }
        let fast = Options::parse("zstd_level=5\nzstd_region_level=12")?;
        let heavy = Options::parse("zstd_level=19\nzstd_region_level=19")?;
        assert_eq!(
            plan.encoding_options(fast.fit(423 << 20)).region_workers,
            11
        );
        assert_eq!(
            plan.encoding_options(heavy.fit(423 << 20)).region_workers,
            7
        );
        assert_eq!(heavy.fit(0).encoder_slots_mib(), (32, 256));
        let small = WorkerBudget {
            cores: 24,
            cache_bytes: 0,
            memory_mib: Some(320),
        };
        assert_eq!(small.encoding_options(heavy.fit(423 << 20)).workers, 3);
        assert!(WorkerBudget::new(Some(256), Some(255)).is_err());
        assert!(WorkerBudget::new(Some(0), None).is_err());
        assert!(WorkerBudget::new(None, Some(usize::MAX)).is_err());
        Ok(())
    }
}
