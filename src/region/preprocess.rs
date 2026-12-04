//! 当前分卷格式使用的可逆 MCA 编码。
use super::*;
mod fields;
mod linear;
mod stale;
pub(crate) mod times;
pub(crate) use fields::Plan as FieldPlan;
mod nbt;
use super::spans::Spans;
use bincode::Options;
pub(crate) use nbt::palette;
const LINEAR_MAGIC: &[u8; 5] = b"AMCP3";
const FIELD_MAGIC: &[u8; 5] = b"AMCP4";
const EXPERIMENT_MAGIC: &[u8; 5] = b"AMCP5";
const PREDICTIVE_MAGIC: &[u8; 5] = b"AMCP6";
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
    Literal(#[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")] Vec<u8>),
    Reserved, // 保留磁盘枚举编号 1，不解释其载荷。
    Linear(Box<linear::LinearLayout>, Box<Lanes>),
    Fields(Box<linear::LinearLayout>, Box<Lanes>, Box<fields::Pool>),
    Experimental(
        Box<linear::LinearLayout>,
        Box<Lanes>,
        Option<Box<fields::Pool>>,
        Vec<stale::Stale>,
    ),
}

#[derive(Default, Serialize, Deserialize)]
struct Lanes {
    records: Vec<Control>,
    #[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")]
    text: Vec<u8>,
    #[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")]
    xor: Vec<u8>,
    #[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")]
    opaque: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
enum Layout {
    Dense(#[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")] Vec<u8>),
    Sparse {
        size: usize,
        #[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")]
        mask: Vec<u8>,
        #[serde(serialize_with = "write_bytes", deserialize_with = "read_bytes")]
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
    Reserved, // 保留编号 4；后续控制记录不能重新编号。
    Fields(u8, FieldPlan),
    Times(u8, Vec<times::TimeEdit>),
    PaletteCopies {
        k: u8,
        edits: Vec<palette::Edit>,
        ops: Vec<(u32, u32, u32)>,
        len: usize,
    },
}

fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, rest) = src.split_at_checked(n).context("truncated column")?;
    *src = rest;
    Ok(part)
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Linear,
    Fields,
    Experimental,
    Predictive,
}

// 仅在独立帧实际抽出实体残留时才有第二个候选。外层用实际配置压缩后择小。
pub struct Packed {
    primary: Vec<u8>,
    alternative: Option<Vec<u8>>,
}

impl Packed {
    // 只保留较小的最终载荷。相等时选原布局，恢复时可以少处理实体残留。
    pub fn compress(
        self,
        mut compress: impl FnMut(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<(usize, Vec<u8>)> {
        let mut winner = (self.primary.len(), compress(&self.primary)?);
        drop(self.primary);
        if let Some(wire) = self.alternative {
            let bytes = compress(&wire)?;
            if bytes.len() <= winner.1.len() {
                winner = (wire.len(), bytes);
            }
        }
        Ok(winner)
    }
}

fn layout_body(
    layout: Box<linear::LinearLayout>,
    lanes: Box<Lanes>,
    pool: Option<Box<fields::Pool>>,
    extended: bool,
    records: Vec<stale::Stale>,
) -> Body {
    if extended || !records.is_empty() {
        Body::Experimental(layout, lanes, pool, records)
    } else if let Some(pool) = pool {
        Body::Fields(layout, lanes, pool)
    } else {
        Body::Linear(layout, lanes)
    }
}

#[cfg(test)]
pub(super) fn pack(input: &[u8], base: Option<&[u8]>, workers: usize) -> Result<Vec<u8>> {
    Ok(pack_candidates(input, base, workers)?.primary)
}

pub fn pack_candidates(input: &[u8], base: Option<&[u8]>, workers: usize) -> Result<Packed> {
    ensure!(
        input.len() <= MAX_MCA && base.is_none_or(|b| b.len() <= MAX_MCA),
        "MCA exceeds filter limit"
    );
    let mut independent_alternative = None;
    let mut predictive = false;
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
                    Record::PaletteSpans(k, edits, s) => {
                        predictive = true;
                        total += edits.iter().map(|e| e.wire_budget()).sum::<usize>()
                            + s.copies.len() * 12;
                        c.text.extend_from_slice(&s.literals);
                        Control::PaletteCopies {
                            k,
                            edits,
                            ops: s.copies,
                            len: s.literals.len(),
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
                };
                ensure!(
                    c.text.len() + c.xor.len() + c.opaque.len() + total <= MAX_WIRE,
                    "preprocessed data exceeds filter limit"
                );
                c.records.push(control);
                Ok(())
            },
        )?;
        let stale::Collected {
            records,
            independent_entities,
        } = stale::collect(&mut region, base);
        let layout = Box::new(linear::LinearLayout::pack(&region, prior.as_ref(), base));
        predictive |= (base.is_some() && !records.is_empty()) || !independent_entities.is_empty();
        if !independent_entities.is_empty() {
            for r in &independent_entities {
                region.gaps.to_mut()[r.clone()].copy_from_slice(&input[r.clone()]);
            }
            independent_alternative = Some((
                Box::new(linear::LinearLayout::pack(&region, None, None)),
                independent_entities,
            ));
        }
        layout_body(
            layout,
            Box::new(c),
            grouped.then(|| Box::new(fields.pool)),
            timed || predictive,
            records,
        )
    } else {
        Body::Literal(input.to_vec())
    };
    let mut frame = Frame {
        size: input.len(),
        digest: *blake3::hash(input).as_bytes(),
        base: base.map(|b| *blake3::hash(b).as_bytes()),
        body,
    };
    let primary = serialize(&frame, predictive);
    let alternative = if let Some((layout, entities)) = independent_alternative {
        let Body::Experimental(_, lanes, pool, mut records) = frame.body else {
            unreachable!()
        };
        records.retain(|r| {
            entities
                .binary_search_by_key(&(r.sector as usize), |range| range.start / 4096)
                .is_err()
        });
        // 两种表示共享已编码的槽和字段池，只有间隙及残留表不同。
        frame.body = layout_body(layout, lanes, pool, false, records);
        serialize(&frame, false).ok()
    } else {
        None
    };
    match (primary, alternative) {
        (Ok(primary), alternative) => Ok(Packed {
            primary,
            alternative,
        }),
        (Err(_), Some(primary)) => Ok(Packed {
            primary,
            alternative: None,
        }),
        (Err(e), None) => Err(e),
    }
}

fn serialize(frame: &Frame, predictive: bool) -> Result<Vec<u8>> {
    let mut out = match frame.body {
        Body::Experimental(..) if predictive => PREDICTIVE_MAGIC,
        Body::Experimental(..) => EXPERIMENT_MAGIC,
        Body::Fields(..) => FIELD_MAGIC,
        _ => LINEAR_MAGIC,
    }
    .to_vec();
    let options = bincode::DefaultOptions::new()
        .with_varint_encoding()
        .with_limit((MAX_WIRE - LINEAR_MAGIC.len()) as u64);
    options.serialize_into(&mut out, frame)?;
    Ok(out)
}

pub fn unpack(input: &[u8], base: Option<&[u8]>) -> Result<Vec<u8>> {
    ensure!(
        input.len() <= MAX_WIRE && base.is_none_or(|b| b.len() <= MAX_MCA),
        "filter input too large"
    );
    let (format, bytes) = if let Some(bytes) = input.strip_prefix(LINEAR_MAGIC) {
        (Format::Linear, bytes)
    } else if let Some(bytes) = input.strip_prefix(FIELD_MAGIC) {
        (Format::Fields, bytes)
    } else if let Some(bytes) = input.strip_prefix(EXPERIMENT_MAGIC) {
        (Format::Experimental, bytes)
    } else if let Some(bytes) = input.strip_prefix(PREDICTIVE_MAGIC) {
        (Format::Predictive, bytes)
    } else {
        anyhow::bail!("unsupported MCA frame format")
    };
    let wire_timer = crate::metrics::time(&crate::metrics::RESTORE_REGION_WIRE_US);
    let f: Frame = bincode::DefaultOptions::new()
        .with_varint_encoding()
        .with_limit(MAX_WIRE as u64)
        .reject_trailing_bytes()
        .deserialize(bytes)?;
    drop(wire_timer);
    ensure!(f.size <= MAX_MCA, "MCA exceeds filter limit");
    ensure!(
        f.base == base.map(|b| *blake3::hash(b).as_bytes()),
        "missing, unexpected or incorrect base MCA"
    );
    let out = match f.body {
        Body::Literal(v) if format == Format::Linear => v,
        region => {
            let prior = base.and_then(AnvilInput::new);
            let mut stale = Vec::new();
            let (template, c, pool) = match region {
                Body::Experimental(layout, lanes, pool, records)
                    if matches!(format, Format::Experimental | Format::Predictive) =>
                {
                    ensure!(
                        records.len() <= f.size / 4096
                            && (format == Format::Predictive
                                || records.is_empty()
                                || base.is_none()),
                        "invalid stale record table"
                    );
                    stale = records;
                    (layout.unpack(f.size, prior.as_ref(), base)?, *lanes, pool)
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
                        ensure!(
                            matches!(format, Format::Experimental | Format::Predictive),
                            "unexpected time control"
                        );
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
                    Control::PaletteCopies { k, edits, ops, len } => {
                        ensure!(
                            format == Format::Predictive && base.is_some() && k <= 9,
                            "unexpected palette control"
                        );
                        Record::PaletteSpans(
                            k,
                            edits,
                            Spans {
                                copies: ops,
                                literals: take(&mut text, len)?.to_vec(),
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
                    Control::Reserved => anyhow::bail!("unsupported MCA control record"),
                })
            })?;
            ensure!(
                records.next().is_none()
                    && text.is_empty()
                    && xor_lane.is_empty()
                    && opaque.is_empty(),
                "unused column data"
            );
            stale::restore(&mut out, stale, base, format == Format::Predictive)?;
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

#[cfg(test)]
#[test]
fn only_current_mca_formats_are_accepted() -> Result<()> {
    let mut wire = pack(b"literal", None, 1)?;
    assert_eq!(unpack(&wire, None)?, b"literal");
    for magic in [b"AMCP1", b"AMCP2", b"AMCP7"] {
        wire[..5].copy_from_slice(magic);
        assert_eq!(
            unpack(&wire, None).unwrap_err().to_string(),
            "unsupported MCA frame format"
        );
    }
    Ok(())
}

#[cfg(test)]
mod predictive_tests;
