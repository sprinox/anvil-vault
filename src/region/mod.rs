use anyhow::{Context, Result, ensure};

mod preprocess;
mod spans;
pub use preprocess::{pack_experimental as pack, unpack};
pub const MAX_REGION: usize = 16 << 20;
pub const MAX_WIRE: usize = 64 << 20;
pub fn valid(data: &[u8]) -> bool {
    Region::ranges(data).is_some()
}
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    ops::Range,
};

#[derive(Serialize, Deserialize)]
struct Patch {
    prefix: usize,
    suffix: usize,
    xor: bool,
    middle: Vec<u8>,
}

impl Patch {
    fn new(base: &[u8], data: &[u8], xor: bool) -> Self {
        let prefix = base.iter().zip(data).take_while(|(a, b)| a == b).count();
        let suffix = base[prefix..]
            .iter()
            .rev()
            .zip(data[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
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
        let mut result = Vec::with_capacity(self.prefix + self.middle.len() + self.suffix);
        result.extend_from_slice(&base[..self.prefix]);
        result.extend(self.middle);
        result.extend_from_slice(&base[base.len() - self.suffix..]);
        Ok(result)
    }
}

// Ranges cover only the payload. Lengths, codec bytes and all unallocated bytes stay in the template.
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
    let mut decoder = ZlibDecoder::new(payload);
    (&mut decoder).take(LIMIT + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= LIMIT && decoder.total_in() == payload.len() as u64).then_some(out)
}
fn deflate(data: &[u8], level: u8) -> Result<Vec<u8>> {
    let mut e = ZlibEncoder::new(Vec::new(), Compression::new(level.into()));
    e.write_all(data)?;
    Ok(e.finish()?)
}
fn exact_recipe(payload: &[u8]) -> Option<(u8, Vec<u8>)> {
    let _t = crate::metrics::time(&crate::metrics::EXACT_RECIPE_US);
    let raw = inflate(payload)?;
    let levels: &[u8] = match payload.get(1)? >> 6 {
        0 => &[1, 0],
        1 => &[3, 2, 4, 5],
        2 => &[6],
        _ => &[9, 7, 8],
    };
    for &k in levels {
        if deflate(&raw, k).ok()?.as_slice() == payload {
            return Some((k, raw));
        }
    }
    None
}

#[derive(Serialize, Deserialize)]
enum Head {
    Anvil(Patch),
    AnvilWithResidue(Patch, Vec<u16>),
}
#[derive(Serialize, Deserialize)]
enum Record {
    Same,
    Stored(Vec<u8>),
    Recipe(u8, Predictor, Patch),

    TemporalSpans(u8, super::region::spans::Spans),

    StableRecipe(u8, Predictor, Patch, Vec<preprocess::PaletteUndo>),

    Fields(u8, preprocess::FieldPlan),

    Times(u8, Vec<preprocess::times::TimeEdit>),
}
#[derive(Clone, Copy, PartialEq)]
pub enum Method {
    Old,

    Bytes,

    Timed,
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
    fn masked_template(&self) -> Vec<u8> {
        let mut template = self.gaps.to_vec();
        for range in self.region.slots.iter().flatten() {
            template[range.clone()].fill(0);
        }
        template
    }
    fn payload(&self, slot: usize) -> Option<(u8, &'a [u8])> {
        let r = self.region.slots[slot].clone()?;
        Some((self.data[r.start - 1], &self.data[r]))
    }
}
fn predict_template(old: Option<&AnvilInput>, stale: &[u16]) -> Result<Vec<u8>> {
    let Some(old) = old else {
        ensure!(stale.is_empty(), "missing prior layout");
        return Ok(Vec::new());
    };
    let mut template = old.masked_template();
    for slot in stale {
        let range = old
            .region
            .slots
            .get(usize::from(*slot))
            .and_then(Clone::clone)
            .context("invalid stale slot")?;
        template[range.clone()].copy_from_slice(&old.data[range]);
    }
    Ok(template)
}
fn region_head(new: &AnvilInput, old: Option<&AnvilInput>) -> Result<Head> {
    let template = new.masked_template();
    // Relocation can leave the previous compressed record in a newly free sector.
    let mut stale = Vec::new();
    if let Some(prior) = old {
        for (slot, range) in prior.region.slots.iter().enumerate() {
            if let Some(r) = range
                && !r.is_empty()
                && prior.data[r.clone()].iter().any(|&b| b != 0)
                && template.get(r.clone()) == Some(&prior.data[r.clone()])
            {
                stale.push(slot as u16);
            }
        }
    }
    let predicted = predict_template(old, &stale)?;
    let patch = Patch::new(&predicted, &template, true);
    Ok(if stale.is_empty() {
        Head::Anvil(patch)
    } else {
        Head::AnvilWithResidue(patch, stale)
    })
}
// Only recipe discovery is independent. Predictors, field dictionaries and wire records
// still advance in slot order. One bounded handoff per helper limits inflated buffers.
fn visit_records(
    new: &AnvilInput,
    old: Option<&AnvilInput>,
    workers: usize,
    method: Method,
    fresh: impl FnMut(u8, &[u8]) -> Option<Record>,
    emit: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    if crate::metrics::enabled() {
        crate::metrics::RECIPE_LANES_PEAK.fetch_max(1, std::sync::atomic::Ordering::Relaxed);
    }
    let serial = |payload: &[u8]| Ok(exact_recipe(payload));
    if workers <= 1 {
        return encode_records(new, old, method, serial, fresh, emit);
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
        return encode_records(new, old, method, serial, fresh, emit);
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
            method,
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
    _method: Method,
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

            if _method == Method::Timed
                && let Some(edits) = temporal
                    .as_deref()
                    .and_then(|b| preprocess::times::detect(b, &raw))
            {
                neighbor = raw;
                emit(Record::Times(k, edits))?;
                continue;
            }
            let mut best = Patch::new(&[], &raw, false);
            let mut size = score(&best.middle)?;
            let mut pred = Predictor::Empty;
            for (which, base) in [
                (Predictor::Neighbor, Some(neighbor.as_slice())),
                (Predictor::Temporal, temporal.as_deref()),
            ] {
                if let Some(b) = base.filter(|b| !b.is_empty()) {
                    for xor in [false, true] {
                        let p = Patch::new(b, &raw, xor);
                        let s = score(&p.middle)?;
                        if s < size {
                            best = p;
                            size = s;
                            pred = which;
                        }
                    }
                }
            }
            let record = Record::Recipe(k, pred, best);

            let record = if _method != Method::Old
                && let Some(base) = temporal.as_deref()
                && let Some(spans) = super::region::spans::candidate(base, &raw)
            {
                let candidate = Record::TemporalSpans(k, spans);
                if score(&bincode::serialize(&candidate)?)? < score(&bincode::serialize(&record)?)?
                {
                    candidate
                } else {
                    record
                }
            } else {
                record
            };
            neighbor = raw;
            record
        } else {
            Record::Stored(payload.to_vec())
        };
        emit(record)?;
    }
    Ok(())
}

fn restore_template(head: Head, old: Option<&AnvilInput>) -> Result<Vec<u8>> {
    let (patch, stale) = match head {
        Head::Anvil(p) => (p, Vec::new()),
        Head::AnvilWithResidue(p, s) => (p, s),
    };
    patch.apply(&predict_template(old, &stale)?)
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
            Record::Same => prior.context("missing prior slot")?.1.to_vec(),
            Record::Stored(v) => v,

            Record::Fields(..) => anyhow::bail!("field reference outside AMCP4"),

            Record::Times(k, edits) => {
                let (2, bytes) = prior.context("missing time base")? else {
                    anyhow::bail!("invalid time codec")
                };
                ensure!(k <= 9, "invalid time compression level");
                neighbor = inflate(bytes).context("invalid time stream")?;
                preprocess::times::apply(&mut neighbor, &edits)?;
                deflate(&neighbor, k)?
            }

            Record::TemporalSpans(k, spans) => {
                let (2, old) = prior.context("missing span base")? else {
                    anyhow::bail!("span base is not zlib")
                };
                neighbor = spans.apply(&inflate(old).context("invalid span base")?)?;
                deflate(&neighbor, k)?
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
                deflate(&neighbor, k)?
            }

            Record::StableRecipe(k, pred, p, undo) => {
                let temporal;
                let original_base =
                    prior.and_then(|(c, bytes)| (c == 2).then(|| inflate(bytes)).flatten());
                let previous = match pred {
                    Predictor::Empty => &[][..],
                    Predictor::Neighbor => neighbor.as_slice(),
                    Predictor::Temporal => {
                        temporal = preprocess::stabilize_nbt(
                            original_base
                                .as_deref()
                                .context("invalid temporal stream")?,
                            None,
                        )
                        .0;
                        &temporal
                    }
                };
                neighbor = p.apply(previous)?;
                let original_nbt =
                    preprocess::restore_nbt(&neighbor, &undo, original_base.as_deref())?;
                deflate(&original_nbt, k)?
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
    let err = visit_records(
        &parsed,
        None,
        8,
        Method::Timed,
        |_, _| None,
        |_| anyhow::bail!("stop"),
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "stop");
    Ok(())
}
