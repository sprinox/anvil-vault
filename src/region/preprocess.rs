//! Reversible MCA filters. Historical palette-stable AMCP2 objects remain readable.
use super::*;
mod fields;
mod linear;
mod stale;
pub(crate) mod times;
pub(crate) use fields::Plan as FieldPlan;
mod palette;
use super::spans::Spans;
use bincode::Options;
pub(super) use palette::Undo as PaletteUndo;

const MAGIC: &[u8; 5] = b"AMCP1";
const STABLE_MAGIC: &[u8; 5] = b"AMCP2";
const LINEAR_MAGIC: &[u8; 5] = b"AMCP3";
const FIELD_MAGIC: &[u8; 5] = b"AMCP4";
const EXPERIMENT_MAGIC: &[u8; 5] = b"AMCP5";
const MAX_MCA: usize = super::MAX_REGION;
const MAX_WIRE: usize = super::MAX_WIRE;
const BLOCK: usize = 64;

#[derive(Serialize, Deserialize)]
struct Frame {
    size: usize,
    digest: [u8; 32],
    base: Option<[u8; 32]>,
    body: Body,
}

#[derive(Serialize, Deserialize)]
enum Body {
    Literal(Vec<u8>),
    Region(Box<Columns>),
    Linear(Box<linear::LinearLayout>, Box<Lanes>),
    Fields(Box<linear::LinearLayout>, Box<Lanes>, Box<fields::Pool>),
    Experimental(
        Box<linear::LinearLayout>,
        Box<Lanes>,
        Option<Box<fields::Pool>>,
        Vec<stale::Stale>,
    ),
}

#[derive(Serialize, Deserialize)]
struct Columns {
    prefix: usize,
    suffix: usize,
    stale: Vec<u16>,
    layout: Layout,
    lanes: Lanes,
}

#[derive(Default, Serialize, Deserialize)]
struct Lanes {
    records: Vec<Control>,
    text: Vec<u8>,
    xor: Vec<u8>,
    opaque: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
enum Layout {
    Dense(Vec<u8>),
    Sparse {
        size: usize,
        mask: Vec<u8>,
        values: Vec<u8>,
    },
}

impl Layout {
    fn pack(v: Vec<u8>) -> Self {
        let mut mask = vec![0; v.len().div_ceil(BLOCK * 8)];
        let mut values = Vec::new();
        // 固定宽度的等值比较便于编译器向量化；尾块只读有效字节。
        let (blocks, tail) = v.as_chunks::<BLOCK>();
        for (i, block) in blocks.iter().enumerate() {
            if block != &[0; BLOCK] {
                mask[i / 8] |= 1 << (i % 8);
                values.extend_from_slice(block);
            }
        }
        if tail.iter().any(|&b| b != 0) {
            let i = blocks.len();
            mask[i / 8] |= 1 << (i % 8);
            values.extend_from_slice(tail);
        }
        if mask.len() + values.len() + 8 < v.len() {
            Self::Sparse {
                size: v.len(),
                mask,
                values,
            }
        } else {
            Self::Dense(v)
        }
    }
    fn unpack(self, expected: usize) -> Result<Vec<u8>> {
        match self {
            Self::Dense(v) => {
                ensure!(v.len() == expected, "bad dense layout length");
                Ok(v)
            }
            Self::Sparse { size, mask, values } => {
                ensure!(
                    size == expected && mask.len() == size.div_ceil(BLOCK * 8),
                    "bad sparse layout length"
                );
                let mut out = vec![0; size];
                let mut data = values.as_slice();
                for (i, block) in out.chunks_mut(BLOCK).enumerate() {
                    if mask[i / 8] & (1 << (i % 8)) != 0 {
                        block.copy_from_slice(take(&mut data, block.len())?);
                    }
                }
                ensure!(data.is_empty(), "trailing sparse data");
                Ok(out)
            }
        }
    }
}

#[test]
fn sparse_mask_matches_bytewise_reference() -> Result<()> {
    for len in [0, 1, 63, 64, 65, 127, 128, 511, 512, 513, 579] {
        for pos in 0..=len {
            let mut data = vec![0; len];
            if pos < len {
                data[pos] = 1;
            }
            let mut mask = vec![0; len.div_ceil(512)];
            let mut values = Vec::new();
            for (i, block) in data.chunks(64).enumerate() {
                if block.iter().any(|&b| b != 0) {
                    mask[i / 8] |= 1 << (i % 8);
                    values.extend_from_slice(block);
                }
            }
            let expected = if mask.len() + values.len() + 8 < len {
                Layout::Sparse {
                    size: len,
                    mask,
                    values,
                }
            } else {
                Layout::Dense(data.clone())
            };
            let encoded = Layout::pack(data.clone());
            assert_eq!(
                bincode::serialize(&encoded)?,
                bincode::serialize(&expected)?
            );
            assert_eq!(encoded.unpack(len)?, data);
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
enum Control {
    Same,
    Opaque(usize),
    Recipe {
        k: u8,
        pred: Predictor,
        prefix: usize,
        suffix: usize,
        xor: bool,
        len: usize,
    },
    Copies {
        k: u8,
        ops: Vec<(u32, u32, u32)>,
        len: usize,
    },
    StableRecipe {
        k: u8,
        pred: Predictor,
        prefix: usize,
        suffix: usize,
        xor: bool,
        len: usize,
        undo: Vec<palette::Undo>,
    },
    Fields(u8, FieldPlan),
    Times(u8, Vec<times::TimeEdit>),
}

fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, rest) = src.split_at_checked(n).context("truncated column")?;
    *src = rest;
    Ok(part)
}

pub(super) fn stabilize_nbt(raw: &[u8], base: Option<&[u8]>) -> (Vec<u8>, Vec<PaletteUndo>) {
    palette::stabilize(raw, base)
}
pub(super) fn restore_nbt(
    raw: &[u8],
    undo: &[PaletteUndo],
    base: Option<&[u8]>,
) -> Result<Vec<u8>> {
    palette::restore(raw, undo, base)
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Columns,
    Linear,
    Fields,
    Experimental,
}

// 当前写端按实际使用的控制记录选 AMCP3/4/5。枚举的序号属于历史 wire 格式。
pub fn pack(input: &[u8], base: Option<&[u8]>, workers: usize) -> Result<Vec<u8>> {
    ensure!(
        input.len() <= MAX_MCA && base.is_none_or(|b| b.len() <= MAX_MCA),
        "MCA exceeds filter limit"
    );
    let body = if let Some(mut region) = AnvilInput::new(input) {
        let prior = base.and_then(AnvilInput::new);
        let mut c = Lanes::default();
        let mut total = 0usize;
        let mut fields = fields::Builder::default();
        let mut grouped = false;
        let mut timed = false;
        visit_records(
            &region,
            prior.as_ref(),
            workers,
            |k, raw| fields.split(raw).map(|plan| Record::Fields(k, plan)),
            |record| {
                let control = match record {
                    Record::Fields(k, plan) => {
                        grouped = true;
                        Control::Fields(k, plan)
                    }
                    Record::Times(k, edits) => {
                        timed = true;
                        Control::Times(k, edits)
                    }
                    Record::Same => Control::Same,
                    Record::Stored(v) => {
                        c.opaque.extend_from_slice(&v);
                        Control::Opaque(v.len())
                    }
                    Record::Recipe(k, pred, p) => {
                        (if p.xor { &mut c.xor } else { &mut c.text }).extend_from_slice(&p.middle);
                        Control::Recipe {
                            k,
                            pred,
                            prefix: p.prefix,
                            suffix: p.suffix,
                            xor: p.xor,
                            len: p.middle.len(),
                        }
                    }
                    Record::TemporalSpans(k, s) => {
                        total += s.copies.len() * 12;
                        c.text.extend_from_slice(&s.literals);
                        Control::Copies {
                            k,
                            ops: s.copies,
                            len: s.literals.len(),
                        }
                    }
                    Record::StableRecipe(..) => {
                        anyhow::bail!("unexpected palette-stable record in current encoder")
                    }
                };
                ensure!(
                    c.text.len() + c.xor.len() + c.opaque.len() + total <= MAX_WIRE,
                    "preprocessed data exceeds filter limit"
                );
                c.records.push(control);
                Ok(())
            },
        )?;
        let stale = if base.is_none() {
            stale::collect(&mut region)
        } else {
            Vec::new()
        };
        let layout = Box::new(linear::LinearLayout::pack(&region, prior.as_ref(), base));
        let lanes = Box::new(c);
        if timed || !stale.is_empty() {
            Body::Experimental(layout, lanes, grouped.then(|| Box::new(fields.pool)), stale)
        } else if grouped {
            Body::Fields(layout, lanes, Box::new(fields.pool))
        } else {
            Body::Linear(layout, lanes)
        }
    } else {
        Body::Literal(input.to_vec())
    };
    let frame = Frame {
        size: input.len(),
        digest: *blake3::hash(input).as_bytes(),
        base: base.map(|b| *blake3::hash(b).as_bytes()),
        body,
    };
    let mut out = match frame.body {
        Body::Experimental(..) => EXPERIMENT_MAGIC,
        Body::Fields(..) => FIELD_MAGIC,
        _ => LINEAR_MAGIC,
    }
    .to_vec();
    let options = bincode::DefaultOptions::new()
        .with_varint_encoding()
        .with_limit((MAX_WIRE - MAGIC.len()) as u64);
    options.serialize_into(&mut out, &frame)?;
    Ok(out)
}

pub fn unpack(input: &[u8], base: Option<&[u8]>) -> Result<Vec<u8>> {
    ensure!(
        input.len() <= MAX_WIRE && base.is_none_or(|b| b.len() <= MAX_MCA),
        "filter input too large"
    );
    let (format, stable_format, bytes) = if let Some(bytes) = input.strip_prefix(STABLE_MAGIC) {
        (Format::Columns, true, bytes)
    } else if let Some(bytes) = input.strip_prefix(MAGIC) {
        (Format::Columns, false, bytes)
    } else if let Some(bytes) = input.strip_prefix(EXPERIMENT_MAGIC) {
        (Format::Experimental, false, bytes)
    } else if let Some(bytes) = input.strip_prefix(FIELD_MAGIC) {
        (Format::Fields, false, bytes)
    } else if let Some(bytes) = input.strip_prefix(LINEAR_MAGIC) {
        (Format::Linear, false, bytes)
    } else {
        anyhow::bail!("not an AMCP preprocessed stream")
    };
    let f: Frame = bincode::DefaultOptions::new()
        .with_varint_encoding()
        .with_limit(MAX_WIRE as u64)
        .reject_trailing_bytes()
        .deserialize(bytes)?;
    ensure!(f.size <= MAX_MCA, "MCA exceeds filter limit");
    ensure!(
        f.base == base.map(|b| *blake3::hash(b).as_bytes()),
        "missing, unexpected or incorrect base MCA"
    );
    let out = match f.body {
        Body::Literal(v) => v,
        region => {
            let prior = base.and_then(AnvilInput::new);
            let mut stale = Vec::new();
            let (template, c, pool) = match region {
                Body::Experimental(layout, lanes, pool, records)
                    if format == Format::Experimental =>
                {
                    ensure!(
                        records.len() <= f.size / 4096 && (records.is_empty() || base.is_none()),
                        "invalid stale record table"
                    );
                    stale = records;
                    (layout.unpack(f.size, prior.as_ref(), base)?, *lanes, pool)
                }
                Body::Region(c) if format == Format::Columns => {
                    ensure!(c.stale.len() <= 1024, "too many slots");
                    let middle_len = f
                        .size
                        .checked_sub(c.prefix)
                        .and_then(|n| n.checked_sub(c.suffix))
                        .context("bad layout patch")?;
                    let p = Patch {
                        prefix: c.prefix,
                        suffix: c.suffix,
                        xor: true,
                        middle: c.layout.unpack(middle_len)?,
                    };
                    let template = p.apply(&predict_template(prior.as_ref(), &c.stale)?)?;
                    (template, c.lanes, None)
                }
                Body::Linear(layout, lanes) if format == Format::Linear => {
                    (layout.unpack(f.size, prior.as_ref(), base)?, *lanes, None)
                }
                Body::Fields(layout, lanes, pool) if format == Format::Fields => (
                    layout.unpack(f.size, prior.as_ref(), base)?,
                    *lanes,
                    Some(pool),
                ),
                _ => anyhow::bail!("layout does not match AMCP version"),
            };
            ensure!(c.records.len() <= 1024, "too many records");
            let (mut text, mut xor_lane, mut opaque) =
                (c.text.as_slice(), c.xor.as_slice(), c.opaque.as_slice());
            let mut records = c.records.into_iter();
            let mut out = restore_slots(template, prior.as_ref(), || {
                Ok(match records.next().context("missing control record")? {
                    Control::Fields(k, plan) => {
                        ensure!(k <= 9, "invalid field compression level");
                        let raw = pool.as_ref().context("missing field pool")?.join(plan)?;
                        Record::Recipe(
                            k,
                            Predictor::Empty,
                            Patch {
                                prefix: 0,
                                suffix: 0,
                                xor: false,
                                middle: raw,
                            },
                        )
                    }
                    Control::Times(k, edits) => {
                        ensure!(format == Format::Experimental, "unexpected time control");
                        Record::Times(k, edits)
                    }
                    Control::Same => Record::Same,
                    Control::Opaque(n) => Record::Stored(take(&mut opaque, n)?.to_vec()),
                    Control::Recipe {
                        k,
                        pred,
                        prefix,
                        suffix,
                        xor,
                        len,
                    } => {
                        ensure!(
                            k <= 9
                                && prefix
                                    .checked_add(suffix)
                                    .and_then(|n| n.checked_add(len))
                                    .is_some_and(|n| n <= (8 << 20)),
                            "invalid recipe"
                        );
                        let lane = if xor { &mut xor_lane } else { &mut text };
                        Record::Recipe(
                            k,
                            pred,
                            Patch {
                                prefix,
                                suffix,
                                xor,
                                middle: take(lane, len)?.to_vec(),
                            },
                        )
                    }
                    Control::Copies { k, ops, len } => {
                        ensure!(k <= 9, "invalid compression level");
                        Record::TemporalSpans(
                            k,
                            Spans {
                                copies: ops,
                                literals: take(&mut text, len)?.to_vec(),
                            },
                        )
                    }
                    Control::StableRecipe {
                        k,
                        pred,
                        prefix,
                        suffix,
                        xor,
                        len,
                        undo,
                    } => {
                        ensure!(
                            stable_format
                                && k <= 9
                                && prefix
                                    .checked_add(suffix)
                                    .and_then(|n| n.checked_add(len))
                                    .is_some_and(|n| n <= (8 << 20)),
                            "invalid stable recipe"
                        );
                        let lane = if xor { &mut xor_lane } else { &mut text };
                        Record::StableRecipe(
                            k,
                            pred,
                            Patch {
                                prefix,
                                suffix,
                                xor,
                                middle: take(lane, len)?.to_vec(),
                            },
                            undo,
                        )
                    }
                })
            })?;
            ensure!(
                records.next().is_none()
                    && text.is_empty()
                    && xor_lane.is_empty()
                    && opaque.is_empty(),
                "unused column data"
            );
            stale::restore(&mut out, stale)?;
            out
        }
    };
    ensure!(
        out.len() == f.size && blake3::hash(&out).as_bytes() == &f.digest,
        "restored MCA checksum mismatch"
    );
    Ok(out)
}

#[cfg(test)]
#[test]
fn relocated_slot_keeps_original_layout_and_chooses_required_wire_version() -> Result<()> {
    fn sample(sector: usize, time: i64, with_fields: bool) -> Result<Vec<u8>> {
        let mut nbt = b"\x0a\0\0\x04\0\x0aLastUpdate".to_vec();
        nbt.extend_from_slice(&time.to_be_bytes());
        if with_fields {
            nbt.extend_from_slice(
                b"\x09\0\x08sections\x0a\0\0\0\x01\x07\0\x0aBlockLight\0\0\0\x03abc\0",
            );
        }
        nbt.push(0);
        let payload = deflate(&nbt, 6)?;
        let mut region = vec![0; 4 * 4096 + 9];
        region[..4].copy_from_slice(&((sector as u32) << 8 | 1).to_be_bytes());
        region[4096..4100].copy_from_slice(&(time as u32).to_be_bytes());
        let pos = sector * 4096;
        region[pos..pos + 4].copy_from_slice(&(payload.len() as u32 + 1).to_be_bytes());
        region[pos + 4] = 2;
        region[pos + 5..pos + 5 + payload.len()].copy_from_slice(&payload);
        region[2 * 4096 + 999] = 0xfc;
        region[4 * 4096..].copy_from_slice(b"tail data");
        Ok(region)
    }
    let plain = sample(2, 100, false)?;
    let parent = sample(2, 100, true)?;
    let moved = sample(3, 101, true)?;
    for (raw, base, magic) in [
        (&plain, None, LINEAR_MAGIC),
        (&parent, None, FIELD_MAGIC),
        (&moved, Some(parent.as_slice()), EXPERIMENT_MAGIC),
    ] {
        let wire = pack(raw, base, 1)?;
        assert!(wire.starts_with(magic));
        assert_eq!(unpack(&wire, base)?, *raw);
        if base.is_some() {
            assert!(unpack(&wire, Some(&plain)).is_err());
        }
    }
    Ok(())
}
