//! Independent frames. MCA predictors are admitted only after exact zlib replay.
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use lzma_rust2::{Lzma2Options, Lzma2Reader, Lzma2Writer};
use std::io::{Read, Write};

pub const BLOCK: usize = 256 * 1024;
const FRAME: usize = 2 * 1024 * 1024;
const DICT: u32 = 256 * 1024;

#[derive(Clone, Copy, PartialEq)]
pub enum CompressionMode {
    Store,
    Zstd,
    Lzma2,
}
#[derive(Clone, Copy)]
pub struct Options {
    pub mode: CompressionMode,
    pub mca: bool,
    pub workers: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            mode: CompressionMode::Zstd,
            mca: true,
            workers: 4,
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
            match (k.trim(), v.trim()) {
                ("compression", "zstd") => cfg.mode = CompressionMode::Zstd,
                ("compression", "lzma2") => cfg.mode = CompressionMode::Lzma2,
                ("compression", "store") => cfg.mode = CompressionMode::Store,
                ("preprocess", "exact-zlib") => cfg.mca = true,
                ("preprocess", "off") => cfg.mca = false,
                ("workers", n) => {
                    cfg.workers = n.parse()?;
                    ensure!((1..=16).contains(&cfg.workers), "workers must be 1..16");
                }
                _ => bail!("unknown setting: {line}"),
            }
        }
        Ok(cfg)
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
        self
    }
}

fn zlib(bytes: &[u8], level: u8) -> Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(level.into()));
    enc.write_all(bytes)?;
    Ok(enc.finish()?)
}
fn recipe(payload: &[u8], limit: usize) -> Option<(u8, Vec<u8>)> {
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
        .find_map(|&l| (zlib(&raw, l).ok()?.as_slice() == payload).then_some(l))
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
        let bytes = zlib(take(&mut src, raw)?, level)?;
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
        let (base, bytes) = match cfg.mode {
            CompressionMode::Zstd => (1, zstd::bulk::compress(input, 5)?),
            CompressionMode::Lzma2 => {
                let mut opts = Lzma2Options::with_preset(4);
                opts.lzma_options.dict_size = DICT;
                let mut w = Lzma2Writer::new(Vec::new(), opts);
                w.write_all(input)?;
                (2, w.finish()?)
            }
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
        if self.tag != 8 {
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
        bytes.extend(zstd::bulk::compress(&patch, 3)?);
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
        ensure!(size <= BLOCK && size == self.inner, "invalid delta size");
        let mut bytes = zstd::bulk::decompress(self.bytes.get(32..).context("short patch")?, size)?;
        ensure!(bytes.len() == size, "short XOR patch");
        for (b, o) in bytes.iter_mut().zip(old) {
            *b ^= o;
        }
        Ok(bytes)
    }
    pub fn decode(self, size: usize) -> Result<Vec<u8>> {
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
