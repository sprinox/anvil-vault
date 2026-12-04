use anyhow::{Context, Result, ensure};

mod byte_scan;
#[cfg(test)]
mod guardian_bench;
mod preprocess;
#[cfg(test)]
mod simd_bench;
mod spans;
#[cfg(test)]
use preprocess::pack;
pub use preprocess::{pack_candidates, unpack};
pub const MAX_REGION: usize = 16 << 20;
pub const MAX_WIRE: usize = 64 << 20;
pub fn valid(data: &[u8]) -> bool {
    Region::ranges(data).is_some()
}
#[cfg(test)]
use crate::codec::deflate;
use crate::codec::restore_zlib;
use flate2::bufread::ZlibDecoder;
#[cfg(test)]
use flate2::{Compression, write::ZlibEncoder};
use serde::{Deserialize, Serialize};
use std::{io::Read, ops::Range};

#[cfg(test)]
use std::io::Write;

// bincode 对字节串和 u8 序列使用相同的长度前缀。整段交给 writer，可以一次复制。
fn write_bytes<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(bytes)
}

// MCA 帧始终从有界切片解析。先取得合法长度的子切片，再一次复制到结果缓冲区。
fn read_bytes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    <&[u8]>::deserialize(d).map(<[u8]>::to_vec)
}

#[derive(Serialize, Deserialize)]
struct Patch {
    prefix: usize,
    suffix: usize,
    xor: bool,
    #[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")]
    middle: Vec<u8>,
}

impl Patch {
    fn from_bounds(base: &[u8], data: &[u8], prefix: usize, suffix: usize, xor: bool) -> Self {
        let mut middle = data[prefix..data.len() - suffix].to_vec();
        if xor {
            for (x, y) in middle.iter_mut().zip(&base[prefix..base.len() - suffix]) {
                *x ^= y;
            }
        }
        Self {
            prefix,
            suffix,
            xor,
            middle,
        }
    }
    fn apply(mut self, base: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            self.prefix <= base.len() && self.suffix <= base.len() - self.prefix,
            "invalid patch"
        );
        if self.xor {
            for (x, y) in self
                .middle
                .iter_mut()
                .zip(&base[self.prefix..base.len() - self.suffix])
            {
                *x ^= y;
            }
        }
        if self.prefix == 0 && self.suffix == 0 {
            return Ok(self.middle);
        }
        let mut result = Vec::with_capacity(self.prefix + self.middle.len() + self.suffix);
        result.extend_from_slice(&base[..self.prefix]);
        result.extend(self.middle);
        result.extend_from_slice(&base[base.len() - self.suffix..]);
        Ok(result)
    }
}

// 这里只返回活跃载荷的范围。长度、压缩类型、未分配扇区和文件尾均由布局编码保存。
struct Region {
    slots: Vec<Option<Range<usize>>>,
}
impl Region {
    fn ranges(data: &[u8]) -> Option<Vec<Option<Range<usize>>>> {
        if data.len() < 8192 {
            return None;
        }
        let mut sectors = vec![false; data.len().div_ceil(4096)];
        let mut slots = Vec::with_capacity(1024);
        for bytes in data[..4096].as_chunks::<4>().0 {
            let entry = u32::from_be_bytes(*bytes) as usize;
            if entry == 0 {
                slots.push(None);
                continue;
            }
            let first = entry >> 8;
            let count = entry & 255;
            let start = first * 4096;
            let length = u32::from_be_bytes(data.get(start..start + 4)?.try_into().ok()?) as usize;
            if first < 2
                || count == 0
                || length == 0
                || length + 4 > count * 4096
                || start + 4 + length > data.len()
            {
                return None;
            }
            // Some writers omit entire unused sectors at EOF. Still require non-overlapping allocations.
            let end = (first + count).min(sectors.len());
            if sectors[first..end].contains(&true) {
                return None;
            }
            sectors[first..end].fill(true);
            let range = start + 5..start + 4 + length;
            slots.push(Some(range));
        }
        Some(slots)
    }
}

fn inflate(payload: &[u8]) -> Option<Vec<u8>> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut out = Vec::new();
    // 输入切片本身就是 BufRead，直接交给 zlib，省去每个区块的中转缓冲。
    let mut decoder = ZlibDecoder::new(payload);
    (&mut decoder).take(LIMIT + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= LIMIT && decoder.total_in() == payload.len() as u64).then_some(out)
}
fn exact_recipe(payload: &[u8]) -> Option<(u8, Vec<u8>)> {
    crate::codec::recipe(payload, 8 << 20)
}

#[derive(Serialize, Deserialize)]
enum Record {
    Same,
    Stored(Vec<u8>),
    Recipe(u8, Predictor, Patch),

    TemporalSpans(u8, super::region::spans::Spans),

    Fields(u8, preprocess::FieldPlan),

    Times(u8, Vec<preprocess::times::TimeEdit>),
    PaletteSpans(u8, Vec<preprocess::palette::Edit>, spans::Spans),
}
#[derive(Clone, Copy, Serialize, Deserialize)]
enum Predictor {
    Empty,
    Neighbor,
    Temporal,
}

fn score(data: &[u8]) -> Result<usize> {
    let _t = crate::metrics::time(&crate::metrics::SCORE_US);
    Ok(zstd::bulk::compress(data, 1)?.len())
}
// 非 XOR 得分只取决于 raw 的中段。相同边界再次出现时，严格小于的判优规则
// 保证前一次候选已经胜出或被更好的候选淘汰。XOR 仍须按各自的基准计算。
fn select_patch(
    raw: &[u8],
    neighbor: &[u8],
    temporal: Option<&[u8]>,
    mut score: impl FnMut(&[u8]) -> Result<usize>,
) -> Result<(Predictor, Patch)> {
    let mut size = score(raw)?;
    let mut pred = Predictor::Empty;
    let mut best = Patch::from_bounds(&[], raw, 0, 0, false);
    let mut previous_bounds = (0, 0);
    for (which, base) in [
        (Predictor::Neighbor, Some(neighbor)),
        (Predictor::Temporal, temporal),
    ] {
        let Some(base) = base.filter(|b| !b.is_empty()) else {
            continue;
        };
        let prefix = byte_scan::prefix(base, raw);
        let suffix = byte_scan::suffix(&base[prefix..], &raw[prefix..]);
        if (prefix, suffix) != (0, 0) && (prefix, suffix) != previous_bounds {
            let middle = &raw[prefix..raw.len() - suffix];
            let s = score(middle)?;
            if s < size {
                best = Patch::from_bounds(base, raw, prefix, suffix, false);
                size = s;
                pred = which;
            }
        } else {
            crate::metrics::add(&crate::metrics::SCORE_REPEAT_SKIPS, 1);
        }
        previous_bounds = (prefix, suffix);
        let patch = Patch::from_bounds(base, raw, prefix, suffix, true);
        let s = score(&patch.middle)?;
        if s < size {
            best = patch;
            size = s;
            pred = which;
        }
    }
    Ok((pred, best))
}
struct AnvilInput<'a> {
    data: &'a [u8],
    region: Region,
    // Linear layouts only read gaps. Copy bytes on the first stale-payload edit.
    gaps: std::borrow::Cow<'a, [u8]>,
}
impl<'a> AnvilInput<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        Some(Self {
            data,
            region: Region {
                slots: Region::ranges(data)?,
            },
            gaps: std::borrow::Cow::Borrowed(data),
        })
    }
    fn payload(&self, slot: usize) -> Option<(u8, &'a [u8])> {
        let r = self.region.slots[slot].clone()?;
        Some((self.data[r.start - 1], &self.data[r]))
    }
}
// 只有精确 zlib 配方可以并行试算。预测缓冲区和字段池必须按槽号推进，
// 所以每个工作线程按有界通道交付结果，主线程仍按原槽序消费。
fn visit_records(
    new: &AnvilInput,
    old: Option<&AnvilInput>,
    workers: usize,
    fresh: impl FnMut(u8, &[u8]) -> Option<Record>,
    emit: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    if crate::metrics::enabled() {
        crate::metrics::RECIPE_LANES_PEAK.fetch_max(1, std::sync::atomic::Ordering::Relaxed);
    }
    let serial = |payload: &[u8]| Ok(exact_recipe(payload));
    if workers <= 1 {
        return encode_records(new, old, serial, fresh, emit);
    }
    let inputs: Vec<_> = (0..new.region.slots.len())
        .filter_map(|slot| {
            let (codec, bytes) = new.payload(slot)?;
            (codec == 2
                && !old
                    .and_then(|o| o.payload(slot))
                    .is_some_and(|(_, b)| b == bytes))
            .then_some(bytes)
        })
        .collect();
    let lanes = workers.min(inputs.len().div_ceil(8));
    if lanes < 2 {
        return encode_records(new, old, serial, fresh, emit);
    }
    if crate::metrics::enabled() {
        crate::metrics::RECIPE_LANES_PEAK
            .fetch_max(lanes as u64, std::sync::atomic::Ordering::Relaxed);
    }
    std::thread::scope(|scope| {
        let mut results = Vec::new();
        for lane in 1..lanes {
            let work = inputs.iter().skip(lane).step_by(lanes);
            let (tx, rx) = std::sync::mpsc::sync_channel(0);
            scope.spawn(move || {
                for payload in work {
                    if tx.send(exact_recipe(payload)).is_err() {
                        break;
                    }
                }
            });
            results.push(rx);
        }
        let mut index = 0;
        encode_records(
            new,
            old,
            |payload| {
                let lane = index % lanes;
                index += 1;
                if lane == 0 {
                    serial(payload)
                } else {
                    Ok(results[lane - 1].recv()?)
                }
            },
            fresh,
            emit,
        )
    })
}
fn encode_records(
    new: &AnvilInput,
    old: Option<&AnvilInput>,
    mut recipe: impl FnMut(&[u8]) -> Result<Option<(u8, Vec<u8>)>>,
    mut fresh: impl FnMut(u8, &[u8]) -> Option<Record>,
    mut emit: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    let mut neighbor = Vec::new();
    for slot in 0..1024 {
        let Some((codec, payload)) = new.payload(slot) else {
            continue;
        };
        let prior = old.and_then(|o| o.payload(slot));
        // 描述符另行保存。Same 只比较压缩载荷，Same 和 Stored 均不改写 neighbor。
        let record = if prior.is_some_and(|(_, p)| p == payload) {
            Record::Same
        } else if let Some((k, raw)) = (codec == 2).then(|| recipe(payload)).transpose()?.flatten()
        {
            if prior.is_none()
                && let Some(record) = fresh(k, &raw)
            {
                neighbor = raw;
                emit(record)?;
                continue;
            }
            let temporal = prior.and_then(|(c, p)| (c == 2).then(|| inflate(p)).flatten());

            if let Some(edits) = temporal
                .as_deref()
                .and_then(|b| preprocess::times::detect(b, &raw))
            {
                neighbor = raw;
                emit(Record::Times(k, edits))?;
                continue;
            }
            let (pred, best) = select_patch(&raw, &neighbor, temporal.as_deref(), score)?;
            let mut record = Record::Recipe(k, pred, best);
            if let Some(base) = temporal.as_deref() {
                let copies = spans::candidate(base, &raw).map(|p| Record::TemporalSpans(k, p));
                let palette = preprocess::palette::candidate(base, &raw)
                    .map(|(edits, p)| Record::PaletteSpans(k, edits, p));
                let mut candidates = [copies, palette].into_iter().flatten().peekable();
                if candidates.peek().is_some() {
                    let mut best_score = score(&bincode::serialize(&record)?)?;
                    for candidate in candidates {
                        // 映射表、复制指令、字面量一并计分，平局优先普通记录。
                        let cost = score(&bincode::serialize(&candidate)?)?;
                        if cost < best_score {
                            best_score = cost;
                            record = candidate;
                        }
                    }
                }
            }
            neighbor = raw;
            record
        } else {
            Record::Stored(payload.to_vec())
        };
        emit(record)?;
    }
    Ok(())
}

fn restore_slots(
    mut data: Vec<u8>,
    old: Option<&AnvilInput>,
    mut next: impl FnMut() -> Result<Record>,
) -> Result<Vec<u8>> {
    let slots = Region::ranges(&data).context("invalid restored Anvil layout")?;
    let mut neighbor = Vec::new();
    for (slot, r) in slots.into_iter().enumerate() {
        let Some(r) = r else { continue };
        let prior = old.as_ref().and_then(|o| o.payload(slot));
        let record = next()?;
        let payload = match record {
            Record::Same => {
                let previous = prior.context("missing prior slot")?.1;
                ensure!(
                    previous.len() == r.len(),
                    "prior slot {slot} length mismatch"
                );
                data[r].copy_from_slice(previous);
                continue;
            }
            Record::Stored(v) => v,

            Record::Fields(..) => anyhow::bail!("field reference outside AMCP4"),

            Record::Times(k, edits) => {
                let (2, bytes) = prior.context("missing time base")? else {
                    anyhow::bail!("invalid time codec")
                };
                ensure!(k <= 9, "invalid time compression level");
                neighbor = inflate(bytes).context("invalid time stream")?;
                preprocess::times::apply(&mut neighbor, &edits)?;
                restore_zlib(&neighbor, k)?
            }

            Record::PaletteSpans(k, edits, spans) => {
                let (2, old) = prior.context("missing palette base")? else {
                    anyhow::bail!("palette base is not zlib")
                };
                let mut predicted = inflate(old).context("invalid palette base")?;
                preprocess::palette::apply(&mut predicted, &edits)?;
                neighbor = spans.apply(&predicted)?;
                restore_zlib(&neighbor, k)?
            }
            Record::TemporalSpans(k, spans) => {
                let (2, old) = prior.context("missing span base")? else {
                    anyhow::bail!("span base is not zlib")
                };
                neighbor = spans.apply(&inflate(old).context("invalid span base")?)?;
                restore_zlib(&neighbor, k)?
            }
            Record::Recipe(k, pred, p) => {
                let temporal;
                let previous = match pred {
                    Predictor::Empty => &[][..],
                    Predictor::Neighbor => neighbor.as_slice(),
                    Predictor::Temporal => {
                        temporal = inflate(prior.context("missing temporal slot")?.1)
                            .context("invalid temporal stream")?;
                        &temporal
                    }
                };
                neighbor = p.apply(previous)?;
                restore_zlib(&neighbor, k)?
            }
        };
        ensure!(
            payload.len() == r.len(),
            "recompressed slot {slot} length mismatch"
        );
        data[r].copy_from_slice(&payload);
    }
    Ok(data)
}

#[cfg(test)]
#[test]
fn skipped_scores_preserve_predictor_and_patch() -> Result<()> {
    // 旧判优顺序作为对照，比较磁盘编码而不只是能否解码。包含等分、相同边界和不同 XOR 基准。
    for (raw, neighbor, temporal, skips) in [
        (&b"abcd"[..], &b"WXYZ"[..], &b"1234"[..], 2),
        (b"abcd", b"aXXd", b"aYYd", 1),
        (b"abcd", b"abc!", b"!bcd", 0),
        (b"abcd", b"abc!", b"YX", 1),
        (b"abcd", b"abcd", b"abcde", 1),
        (b"", b"x", b"xx", 2),
    ] {
        // 三种评分覆盖等分保留首次、偏好短中段和偏好特定 XOR 字节。
        for rate in [
            |_: &[u8]| 1usize,
            |v: &[u8]| v.len(),
            |v: &[u8]| v.iter().map(|&x| usize::from(x)).sum(),
        ] {
            let mut expected = (Predictor::Empty, Patch::from_bounds(&[], raw, 0, 0, false));
            let mut size = rate(raw);
            for (which, base) in [
                (Predictor::Neighbor, neighbor),
                (Predictor::Temporal, temporal),
            ] {
                let pre = byte_scan::prefix(base, raw);
                let suf = byte_scan::suffix(&base[pre..], &raw[pre..]);
                for xor in [false, true] {
                    let p = Patch::from_bounds(base, raw, pre, suf, xor);
                    let n = rate(&p.middle);
                    if n < size {
                        expected = (which, p);
                        size = n;
                    }
                }
            }
            let mut calls = 0;
            let actual = select_patch(raw, neighbor, Some(temporal), |bytes| {
                calls += 1;
                Ok(rate(bytes))
            })?;
            assert_eq!(calls, 5 - skips);
            assert_eq!(bincode::serialize(&actual)?, bincode::serialize(&expected)?);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn parallel_recipes_preserve_wire_order_and_stop_on_error() -> Result<()> {
    fn sample(changed: bool) -> Result<Vec<u8>> {
        let mut raw = vec![0; 4096 * 67];
        for slot in 0..65usize {
            let sector = slot + 2;
            raw[slot * 4..slot * 4 + 4]
                .copy_from_slice(&(((sector as u32) << 8) | 1).to_be_bytes());
            let content = [slot as u8 + u8::from(changed && slot % 3 != 0); 2048];
            let bytes = if slot % 5 == 0 {
                content[..12].to_vec()
            } else {
                deflate(&content, 6)?
            };
            let start = sector * 4096;
            raw[start..start + 4].copy_from_slice(&(bytes.len() as u32 + 1).to_be_bytes());
            raw[start + 4] = if slot % 7 == 0 { 3 } else { 2 };
            raw[start + 5..start + 5 + bytes.len()].copy_from_slice(&bytes);
        }
        Ok(raw)
    }
    let old = sample(false)?;
    let new = sample(true)?;
    for prior in [None, Some(old.as_slice())] {
        let wire = pack(&new, prior, 8)?;
        assert_eq!(wire, pack(&new, prior, 1)?);
        assert_eq!(unpack(&wire, prior)?, new);
    }
    let parsed = AnvilInput::new(&new).unwrap();
    let err = visit_records(&parsed, None, 8, |_, _| None, |_| anyhow::bail!("stop")).unwrap_err();
    assert_eq!(err.to_string(), "stop");
    Ok(())
}

#[test]
fn reused_zlib_streams_match_independent_encoders() -> Result<()> {
    let mut seed = 317u32;
    let noise: Vec<u8> = (0..131073)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    for level in (0..=9).chain([6, 1, 6]) {
        for data in [
            &noise[..],
            &noise[..0],
            &noise[..16384],
            &noise[..32769],
            &[0; 65536],
        ] {
            let mut reference = ZlibEncoder::new(Vec::new(), Compression::new(level.into()));
            reference.write_all(data)?;
            assert_eq!(deflate(data, level)?, reference.finish()?);
        }
    }
    Ok(())
}

#[test]
fn bulk_byte_lanes_match_sequence_encoding() -> Result<()> {
    use bincode::Options;
    #[derive(Serialize)]
    struct Lane<'a>(#[serde(serialize_with = "write_bytes")] &'a [u8]);
    #[derive(Deserialize)]
    struct OwnedLane(#[serde(deserialize_with = "read_bytes")] Vec<u8>);
    for len in [0, 1, 250, 251, 65535, 65536] {
        let v: Vec<u8> = (0..len).map(|i| i as u8).collect();
        let var = bincode::DefaultOptions::new().with_varint_encoding();
        let bytes = var.serialize(&Lane(&v))?;
        assert_eq!(bytes, var.serialize(&v)?);
        assert_eq!(var.deserialize::<Vec<u8>>(&bytes)?, v);
        assert_eq!(var.deserialize::<OwnedLane>(&bytes)?.0, v);
        assert!(
            var.deserialize::<OwnedLane>(&bytes[..bytes.len() - 1])
                .is_err()
        );
        let fixed = bincode::serialize(&v)?;
        assert_eq!(bincode::serialize(&Lane(&v))?, fixed);
        assert_eq!(bincode::deserialize::<OwnedLane>(&fixed)?.0, v);
    }
    assert!(bincode::deserialize::<OwnedLane>(&u64::MAX.to_le_bytes()).is_err());
    Ok(())
}

#[test]
fn restored_zlib_matches_reference_streams() -> Result<()> {
    use sha2::{Digest, Sha256};
    // 旧构建的原版 zlib 1.4 用 compress2 一次压缩所得 SHA-256，覆盖短匹配、长匹配和窗口滑动。
    let mut pattern: Vec<_> = (0..=255u8).cycle().take(256 * 7).collect();
    pattern.extend(b"ABCD".repeat(2048));
    let raw = pattern.repeat(5);
    for (level, expected) in [
        (
            1,
            "07c170180bd5e54349a2205b586116240b866f656d7f5efe02bd188d29e82442",
        ),
        (
            3,
            "8e278008978b59515c23b77610ece2d267edd9af8ffdd339abaf0c8f4de4789d",
        ),
        (
            6,
            "dd25ac95f062a4bf98e38072b6bee0f8de4ee74e7928d08352ad7dce744ad3ef",
        ),
        (
            9,
            "7e03cbbba5196a332678ec96dbc2f0f15ab017a78599acd25d45f297660c6a89",
        ),
    ] {
        assert_eq!(
            format!("{:x}", Sha256::digest(restore_zlib(&raw, level)?)),
            expected
        );
    }
    Ok(())
}

#[test]
fn slice_inflater_agrees_with_buffered_reader() -> Result<()> {
    // 历史 MCA 可能带有拖尾、短流或坏校验值。保持已有配方的判定边界。
    fn buffered(payload: &[u8]) -> Option<Vec<u8>> {
        let mut decoder = flate2::read::ZlibDecoder::new(payload);
        let mut out = Vec::new();
        (&mut decoder)
            .take((8 << 20) + 1)
            .read_to_end(&mut out)
            .ok()?;
        (out.len() <= 8 << 20 && decoder.total_in() == payload.len() as u64).then_some(out)
    }
    let mut seed = 1u32;
    let raw: Vec<_> = (0..65536)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect();
    let mut payload = deflate(&raw, 6)?;
    for end in [
        0,
        1,
        2,
        32767,
        32768,
        32769,
        payload.len() - 1,
        payload.len(),
    ] {
        assert_eq!(inflate(&payload[..end]), buffered(&payload[..end]));
    }
    payload.push(1);
    assert_eq!(inflate(&payload), buffered(&payload));
    payload[2] ^= 255;
    assert_eq!(inflate(&payload), buffered(&payload));
    Ok(())
}
