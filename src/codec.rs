//! Independent frames. MCA predictors are admitted only after exact zlib replay.
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use lzma_rust2::{Lzma2Options, Lzma2Reader, Lzma2Writer};
use std::io::{Read, Write};

pub const BLOCK: usize = 256 * 1024;
const FRAME: usize = 2 * 1024 * 1024;
const DICT: u32 = 256 * 1024;
const REGION_DICT: u32 = 4 << 20;
pub const REGION_DELTA_ZSTD: u8 = 11;
pub const REGION_DELTA_LZMA: u8 = 12;

#[derive(Clone, Copy, PartialEq)]
pub enum CompressionMode {
    Store,
    Zstd,
    Lzma2,
}
#[derive(Clone, Copy)]
pub struct Options {
    pub rollback_in_place: bool,
    pub unix_tracking: UnixTracking,
    pub mode: CompressionMode,
    pub zstd_level: i32,
    pub zstd_region_level: i32,
    pub lzma2_preset: u32,
    pub lzma2_region_preset: u32,
    pub mca: bool,
    pub mca_min_world_mib: u32,
    pub workers: usize,
    pub region_workers: usize,
    pub recipe_workers: usize,
    pub strict: bool,
    pub memory_mib: Option<usize>,
    pub mca_cache_mib: Option<usize>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnixTracking {
    #[default]
    Full,
    Mtime,
    Watch,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            rollback_in_place: false,
            unix_tracking: UnixTracking::Full,
            mode: CompressionMode::Zstd,
            zstd_level: 16,
            zstd_region_level: 16,
            lzma2_preset: 5,
            lzma2_region_preset: 5,
            mca: true,
            mca_min_world_mib: 32,
            workers: 4,
            region_workers: 0,
            recipe_workers: 1,
            strict: false,
            memory_mib: None,
            mca_cache_mib: None,
        }
    }
}
impl Options {
    pub fn parse(text: &str) -> Result<Self> {
        let mut cfg = Self::default();
        for line in text
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
        {
            let (k, v) = line.split_once('=').context("expected key=value")?;
            let k = k.trim();
            match (k, v.trim()) {
                ("rollback_mode", "staged") => cfg.rollback_in_place = false,
                ("rollback_mode", "in-place") => cfg.rollback_in_place = true,
                ("unix_tracking", "full") => cfg.unix_tracking = UnixTracking::Full,
                ("unix_tracking", "mtime") => cfg.unix_tracking = UnixTracking::Mtime,
                ("unix_tracking", "watch") => cfg.unix_tracking = UnixTracking::Watch,
                ("compression", "zstd") => cfg.mode = CompressionMode::Zstd,
                ("compression", "lzma2") => cfg.mode = CompressionMode::Lzma2,
                ("compression", "store") => cfg.mode = CompressionMode::Store,
                ("zstd_level", n) => cfg.zstd_level = level(k, n, 1, 19)?,
                ("zstd_region_level", n) => cfg.zstd_region_level = level(k, n, 1, 19)?,
                ("lzma2_preset", n) => cfg.lzma2_preset = level(k, n, 0, 9)? as u32,
                ("lzma2_region_preset", n) => cfg.lzma2_region_preset = level(k, n, 0, 9)? as u32,
                ("preprocess", "exact-zlib") => cfg.mca = true,
                ("preprocess", "off") => cfg.mca = false,
                ("mca_min_world_mib", n) => {
                    cfg.mca_min_world_mib = n.parse().context("invalid mca_min_world_mib")?;
                }
                ("workers", "auto") => {
                    cfg.workers = std::thread::available_parallelism().map_or(1, usize::from)
                }
                ("memory_mib", n) => cfg.memory_mib = Some(Self::memory_limit(n)?),
                ("mca_cache_mib", n) => {
                    let size = n.parse::<usize>()?;
                    size.checked_mul(1 << 20)
                        .context("MCA cache size too large")?;
                    cfg.mca_cache_mib = Some(size);
                }
                ("workers", n) => {
                    cfg.workers = n.parse()?;
                    ensure!((1..=16).contains(&cfg.workers), "workers must be 1..16");
                }
                _ => bail!("unknown setting: {line}"),
            }
        }
        Ok(cfg)
    }
    // 高等级 Zstd 会扩大匹配表；即使选 LZMA2，XOR 补丁和区域回退仍使用 Zstd。
    // 这是并行调度的保守预算，不是进程 RSS 的硬上限，也不改变小世界的编码分流。
    pub fn encoder_slots_mib(self) -> (usize, usize) {
        if self.mode == CompressionMode::Store {
            return (32, 256);
        }
        let block = match self.zstd_level {
            1..=9 => 32,
            10..=15 => 48,
            _ => 64,
        };
        let region = match self.zstd_region_level {
            1..=12 => 256,
            13..=16 => 320,
            _ => 384,
        };
        (block, region)
    }

    pub fn memory_limit(text: &str) -> Result<usize> {
        let mib: usize = text.parse().context("invalid memory budget in MiB")?;
        ensure!(mib >= 256, "memory budget must be at least 256 MiB");
        mib.checked_mul(1 << 20)
            .context("memory budget too large")?;
        Ok(mib)
    }
    pub fn fit(mut self, bytes: u64) -> Self {
        let budget = bytes.saturating_mul(2).min(4 << 30);
        if budget < 12 << 20 {
            self.mode = CompressionMode::Store;
            self.mca = false;
        }
        if budget < 40 << 20 && self.mode == CompressionMode::Lzma2 {
            self.mode = CompressionMode::Zstd;
        }
        self.workers = self
            .workers
            .min((budget.saturating_sub(12 << 20) / (32 << 20)).max(1) as usize);
        // fit 只决定整区是否可用。实际并发由 WorkerBudget 扣除缓存后计算。
        self.region_workers = usize::from(
            self.mca
                && self.mode != CompressionMode::Store
                && bytes >= (u64::from(self.mca_min_world_mib) << 20),
        );
        self
    }
}

fn level(key: &str, text: &str, min: i32, max: i32) -> Result<i32> {
    let n: i32 = text
        .parse()
        .with_context(|| format!("{key} must be an integer in {min}..={max}"))?;
    ensure!((min..=max).contains(&n), "{key} must be in {min}..={max}");
    Ok(n)
}

fn lzma2(input: &[u8], preset: u32, dict_limit: u32) -> Result<Vec<u8>> {
    let mut opts = Lzma2Options::with_preset(preset);
    // 裸 LZMA2 帧不记录字典大小。写端可以缩小字典，但不得超过该帧类型读端的上限。
    opts.lzma_options.dict_size = opts.lzma_options.dict_size.min(dict_limit);
    let mut writer = Lzma2Writer::new(Vec::new(), opts);
    writer.write_all(input)?;
    Ok(writer.finish()?)
}

pub(crate) fn deflate(data: &[u8], level: u8) -> Result<Vec<u8>> {
    // 每个线程保留最近使用等级的 zlib 工作区。reset 结束当前流，清空字典并返回本区块的输出。
    type Encoder = ZlibEncoder<Vec<u8>>;
    thread_local! { static ENCODER: std::cell::RefCell<Option<(u8, Encoder)>> = const { std::cell::RefCell::new(None) }; }
    ENCODER.with_borrow_mut(|slot| {
        if slot.as_ref().is_none_or(|(previous, _)| *previous != level) {
            *slot = Some((
                level,
                Encoder::new(Vec::new(), Compression::new(level.into())),
            ));
        }
        let (_, encoder) = slot.as_mut().unwrap();
        let result = encoder
            .write_all(data)
            .and_then(|()| encoder.reset(Vec::new()));
        if result.is_err() {
            *slot = None;
        }
        Ok(result?)
    })
}
pub(crate) fn restore_zlib(data: &[u8], level: u8) -> Result<Vec<u8>> {
    let _timer = crate::metrics::time(&crate::metrics::RESTORE_ZLIB_US);
    deflate(data, level)
}
fn recipe(payload: &[u8], limit: usize) -> Option<(u8, Vec<u8>)> {
    let _t = crate::metrics::time(&crate::metrics::EXACT_RECIPE_US);
    let mut dec = ZlibDecoder::new(payload);
    let mut raw = Vec::new();
    (&mut dec)
        .take(limit as u64 + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > limit || dec.total_in() != payload.len() as u64 {
        return None;
    }
    // Same zlib FLEVEL buckets as the research prototype. Preserve alternate and stale streams verbatim on mismatch.
    let levels: &[u8] = match payload.get(1)? >> 6 {
        0 => &[1, 0],
        1 => &[3, 2, 4, 5],
        2 => &[6],
        _ => &[9, 7, 8],
    };
    levels
        .iter()
        .find_map(|&l| (deflate(&raw, l).ok()?.as_slice() == payload).then_some(l))
        .map(|l| (l, raw))
}
fn transform(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = vec![0, 0];
    let mut end = 0;
    let mut count = 0u16;
    for start in (0..bytes.len().saturating_sub(5)).step_by(4096) {
        if start < end || bytes[start + 4] != 2 {
            continue;
        }
        let size = u32::from_be_bytes(bytes[start..start + 4].try_into().ok()?) as usize;
        let Some(stop) = (start + 4)
            .checked_add(size)
            .filter(|&n| n <= bytes.len() && n > start + 5)
        else {
            continue;
        };
        let payload = &bytes[start + 5..stop];
        let literal = &bytes[end..start + 5];
        let room = FRAME.saturating_sub(out.len() + literal.len() + 13 + bytes.len() - stop);
        if room < 256 {
            continue;
        }
        if let Some((level, raw)) = recipe(payload, room.min(512 << 10)) {
            for n in [literal.len(), payload.len(), raw.len()] {
                out.extend_from_slice(&(n as u32).to_le_bytes());
            }
            out.push(level);
            out.extend_from_slice(literal);
            out.extend_from_slice(&raw);
            count += 1;
            end = stop;
        }
    }
    if count == 0 {
        return None;
    }
    out[..2].copy_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&bytes[end..]);
    Some(out)
}
fn undo(mut src: &[u8], size: usize) -> Result<Vec<u8>> {
    fn take<'a>(s: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        s.split_off(..n).context("short MCA frame")
    }
    fn num(s: &mut &[u8]) -> Result<usize> {
        Ok(u32::from_le_bytes(take(s, 4)?.try_into()?) as usize)
    }
    let count = u16::from_le_bytes(take(&mut src, 2)?.try_into()?);
    let mut out = Vec::with_capacity(size);
    for _ in 0..count {
        let literals = num(&mut src)?;
        let packed = num(&mut src)?;
        let raw = num(&mut src)?;
        ensure!(literals + packed <= size - out.len(), "bad MCA lengths");
        let level = take(&mut src, 1)?[0];
        ensure!(level <= 9, "bad zlib level");
        out.extend_from_slice(take(&mut src, literals)?);
        let bytes = restore_zlib(take(&mut src, raw)?, level)?;
        ensure!(bytes.len() == packed, "zlib recipe mismatch");
        out.extend(bytes);
    }
    ensure!(src.len() == size - out.len(), "bad MCA tail");
    out.extend_from_slice(src);
    Ok(out)
}

pub struct Frame {
    pub tag: u8,
    pub inner: usize,
    pub bytes: Vec<u8>,
}
impl Frame {
    pub fn delta_tag(tag: u8) -> bool {
        matches!(tag, 8 | REGION_DELTA_ZSTD | REGION_DELTA_LZMA)
    }
    pub fn is_region(&self) -> bool {
        matches!(self.tag, 9..=14)
    }

    pub fn region(raw: &[u8], cfg: Options, base: Option<([u8; 32], &[u8])>) -> Result<Self> {
        use crate::region;
        // A filter limit is not a backup failure. Keep oversized representations independent.
        if let Ok(wire) = region::pack(raw, base.map(|(_, b)| b), cfg.recipe_workers) {
            let _t = crate::metrics::time(&crate::metrics::OUTER_ENCODE_US);
            let (tag, compressed) = match cfg.mode {
                CompressionMode::Zstd => (9, zstd::bulk::compress(&wire, cfg.zstd_region_level)?),
                CompressionMode::Lzma2 => (10, lzma2(&wire, cfg.lzma2_region_preset, REGION_DICT)?),
                CompressionMode::Store => bail!("region filter disabled"),
            };
            if compressed.len() + if base.is_some() { 32 } else { 0 } < raw.len() {
                let mut bytes = base.as_ref().map_or_else(Vec::new, |(key, _)| key.to_vec());
                bytes.extend(compressed);
                return Ok(Self {
                    tag: tag + if base.is_some() { 2 } else { 0 },
                    inner: wire.len(),
                    bytes,
                });
            }
        }
        let _t = crate::metrics::time(&crate::metrics::OUTER_ENCODE_US);
        let compressed = zstd::bulk::compress(raw, cfg.zstd_region_level)?;
        let (tag, bytes) = if compressed.len() < raw.len() {
            (14, compressed)
        } else {
            (13, raw.to_vec())
        };
        Ok(Self {
            tag,
            inner: raw.len(),
            bytes,
        })
    }

    fn decode_region(&self, old: Option<&[u8]>, size: usize) -> Result<Vec<u8>> {
        use crate::region;
        ensure!(
            (8192..=region::MAX_REGION).contains(&size)
                && self.bytes.len() <= size
                && self.inner <= region::MAX_WIRE,
            "invalid region lengths"
        );
        let payload = if self.base()?.is_some() {
            &self.bytes[32..]
        } else {
            &self.bytes
        };
        let wire = match self.tag {
            9 | REGION_DELTA_ZSTD => zstd::bulk::decompress(payload, self.inner)?,
            10 | REGION_DELTA_LZMA => {
                let mut wire = Vec::new();
                Lzma2Reader::new(payload, REGION_DICT, None)
                    .take(self.inner as u64 + 1)
                    .read_to_end(&mut wire)?;
                wire
            }
            13 | 14 => {
                ensure!(self.inner == size, "invalid region length");
                let raw = if self.tag == 13 {
                    payload.to_vec()
                } else {
                    zstd::bulk::decompress(payload, size)?
                };
                ensure!(raw.len() == size, "short literal region");
                return Ok(raw);
            }
            _ => bail!("invalid region codec"),
        };
        ensure!(wire.len() == self.inner, "short region representation");
        let raw = region::unpack(&wire, old)?;
        ensure!(raw.len() == size, "short restored region");
        Ok(raw)
    }
    pub fn encode(raw: &[u8], mca: bool, cfg: Options) -> Result<Self> {
        let stored = || Self {
            tag: 0,
            inner: raw.len(),
            bytes: raw.to_vec(),
        };
        if raw.len() < 48 || cfg.mode == CompressionMode::Store {
            return Ok(stored());
        }
        let transformed = (mca && cfg.mca).then(|| transform(raw)).flatten();
        let input = transformed.as_deref().unwrap_or(raw);
        let _t = crate::metrics::time(&crate::metrics::OUTER_ENCODE_US);
        let (base, bytes) = match cfg.mode {
            CompressionMode::Zstd => (1, zstd::bulk::compress(input, cfg.zstd_level)?),
            CompressionMode::Lzma2 => (2, lzma2(input, cfg.lzma2_preset, DICT)?),
            CompressionMode::Store => unreachable!(),
        };
        if bytes.len() >= raw.len() {
            return Ok(stored());
        }
        Ok(Self {
            tag: base + if transformed.is_some() { 4 } else { 0 },
            inner: input.len(),
            bytes,
        })
    }
    pub fn base(&self) -> Result<Option<[u8; 32]>> {
        if !Self::delta_tag(self.tag) {
            return Ok(None);
        }
        Ok(Some(
            self.bytes
                .get(..32)
                .context("short delta frame")?
                .try_into()?,
        ))
    }
    pub fn encode_with_base(
        raw: &[u8],
        mca: bool,
        cfg: Options,
        base: Option<([u8; 32], Vec<u8>)>,
    ) -> Result<Self> {
        let Some((key, old)) = base else {
            return Self::encode(raw, mca, cfg);
        };
        // XOR preserves runs between changed sectors. Zeros encode to a few bytes.
        let patch: Vec<u8> = raw
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ old.get(i).unwrap_or(&0))
            .collect();
        let mut bytes = key.to_vec();
        {
            let _t = crate::metrics::time(&crate::metrics::OUTER_ENCODE_US);
            bytes.extend(zstd::bulk::compress(&patch, cfg.zstd_level)?);
        }
        let short = bytes.len() < raw.len() / 16;
        let delta = Self {
            tag: 8,
            inner: raw.len(),
            bytes,
        };
        if short {
            return Ok(delta);
        }
        let full = Self::encode(raw, mca, cfg)?;
        if delta.bytes.len() + 64 < full.bytes.len() * 3 / 4 {
            Ok(delta)
        } else {
            Ok(full)
        }
    }
    pub fn apply_delta(&self, old: &[u8], size: usize) -> Result<Vec<u8>> {
        if self.is_region() {
            return self.decode_region(Some(old), size);
        }
        ensure!(self.tag == 8, "invalid block delta");
        ensure!(size <= BLOCK && size == self.inner, "invalid delta size");
        let mut bytes = zstd::bulk::decompress(self.bytes.get(32..).context("short patch")?, size)?;
        ensure!(bytes.len() == size, "short XOR patch");
        for (b, o) in bytes.iter_mut().zip(old) {
            *b ^= o;
        }
        Ok(bytes)
    }
    pub fn decode(self, size: usize) -> Result<Vec<u8>> {
        if self.is_region() {
            ensure!(self.base()?.is_none(), "missing region base");
            return self.decode_region(None, size);
        }
        ensure!(
            size <= BLOCK && self.inner <= FRAME && self.bytes.len() <= BLOCK,
            "oversize frame"
        );
        let data = match self.tag {
            0 => self.bytes,
            1 | 5 => zstd::bulk::decompress(&self.bytes, self.inner)?,
            2 | 6 => {
                let mut v = Vec::with_capacity(self.inner);
                Lzma2Reader::new(self.bytes.as_slice(), DICT, None)
                    .take(self.inner as u64 + 1)
                    .read_to_end(&mut v)?;
                v
            }
            _ => bail!("unknown compression tag"),
        };
        ensure!(data.len() == self.inner, "decoded length mismatch");
        if self.tag >= 4 {
            undo(&data, size)
        } else {
            ensure!(data.len() == size, "object length mismatch");
            Ok(data)
        }
    }
}
