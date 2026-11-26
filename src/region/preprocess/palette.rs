//! Conservative reversible canonicalization for chunk palette order.
//! Only palette item bytes and their packed indices are edited. Everything else
//! remains byte-identical, and per-palette inverse permutations restore the NBT.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Undo {
    section: u32,
    kind: u8,
    order: UndoOrder,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum UndoOrder {
    Explicit(Vec<u16>),
    /// Reuse the exact palette order in the prior MCA at the same section.
    FromBase,
}

#[derive(Clone)]
struct Tag {
    id: u8,
    name: Vec<u8>,
    payload: Range<usize>,
    children: Vec<Tag>,
    items: Vec<Tag>,
    list_type: u8,
    array_values: Option<Range<usize>>,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    nodes_left: usize,
}
impl<'a> Parser<'a> {
    fn take(&mut self, n: usize) -> Result<Range<usize>> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| anyhow::anyhow!("NBT length overflow"))?;
        ensure!(end <= self.bytes.len(), "truncated NBT");
        let r = self.pos..end;
        self.pos = end;
        Ok(r)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes[self.take(1)?.start])
    }
    fn u16(&mut self) -> Result<u16> {
        let r = self.take(2)?;
        Ok(u16::from_be_bytes(self.bytes[r].try_into()?))
    }
    fn i32(&mut self) -> Result<i32> {
        let r = self.take(4)?;
        Ok(i32::from_be_bytes(self.bytes[r].try_into()?))
    }
    fn name(&mut self) -> Result<Vec<u8>> {
        let n = self.u16()? as usize;
        Ok(self.bytes[self.take(n)?].to_vec())
    }
    fn named(&mut self) -> Result<Tag> {
        let id = self.byte()?;
        ensure!(id != 0, "unexpected TAG_End");
        let name = self.name()?;
        self.payload(id, name)
    }
    fn payload(&mut self, id: u8, name: Vec<u8>) -> Result<Tag> {
        ensure!(self.depth < 96, "NBT nesting too deep");
        ensure!(self.nodes_left > 0, "NBT node limit");
        self.nodes_left -= 1;
        self.depth += 1;
        let start = self.pos;
        let mut children = Vec::new();
        let mut items = Vec::new();
        let mut list_type = 0;
        let mut array_values = None;
        match id {
            1 => {
                self.take(1)?;
            }
            2 => {
                self.take(2)?;
            }
            3 | 5 => {
                self.take(4)?;
            }
            4 | 6 => {
                self.take(8)?;
            }
            7 | 11 | 12 => {
                let count = self.i32()?;
                ensure!(count >= 0, "negative NBT array length");
                let width = match id {
                    7 => 1usize,
                    11 => 4,
                    _ => 8,
                };
                let n = (count as usize)
                    .checked_mul(width)
                    .ok_or_else(|| anyhow::anyhow!("NBT array length overflow"))?;
                let values = self.take(n)?;
                if id == 12 {
                    array_values = Some(values);
                }
            }
            8 => {
                let n = self.u16()? as usize;
                self.take(n)?;
            }
            9 => {
                list_type = self.byte()?;
                let count = self.i32()?;
                ensure!(
                    count >= 0 && (list_type != 0 || count == 0),
                    "invalid NBT list header"
                );
                ensure!(list_type <= 12, "invalid NBT list type");
                ensure!(
                    count as usize <= self.bytes.len(),
                    "impossible NBT list length"
                );
                ensure!(
                    count as usize <= self.nodes_left,
                    "NBT list exceeds node budget"
                );
                items.reserve(count as usize);
                for _ in 0..count {
                    items.push(self.payload(list_type, Vec::new())?);
                }
            }
            10 => loop {
                let child_id = self.byte()?;
                if child_id == 0 {
                    break;
                }
                ensure!(child_id <= 12, "invalid NBT tag type");
                let child_name = self.name()?;
                children.push(self.payload(child_id, child_name)?);
            },
            _ => anyhow::bail!("invalid NBT tag type {id}"),
        }
        let tag = Tag {
            id,
            name,
            payload: start..self.pos,
            children,
            items,
            list_type,
            array_values,
        };
        self.depth -= 1;
        Ok(tag)
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Blocks = 0,
    Biomes = 1,
    LegacyBlocks = 2,
}
struct Target<'a> {
    section: u32,
    kind: Kind,
    palette: &'a Tag,
    data: Option<&'a Tag>,
    min_bits: usize,
    values: usize,
}
fn child<'a>(tag: &'a Tag, name: &[u8]) -> Option<&'a Tag> {
    tag.children.iter().find(|t| t.name == name)
}
fn targets(root: &Tag) -> Result<Vec<Target<'_>>> {
    ensure!(root.id == 10, "chunk NBT root is not a compound");
    let sections = child(root, b"sections")
        .or_else(|| child(root, b"Level").and_then(|l| child(l, b"Sections")));
    let Some(sections) = sections else {
        return Ok(Vec::new());
    };
    ensure!(
        sections.id == 9 && sections.list_type == 10,
        "sections is not a compound list"
    );
    let mut out = Vec::new();
    for (i, sec) in sections.items.iter().enumerate() {
        ensure!(i <= u32::MAX as usize, "too many NBT sections");
        if let Some(states) = child(sec, b"block_states") {
            ensure!(states.id == 10, "block_states is not a compound");
            if let Some(p) = child(states, b"palette") {
                out.push(Target {
                    section: i as u32,
                    kind: Kind::Blocks,
                    palette: p,
                    data: child(states, b"data"),
                    min_bits: 4,
                    values: 4096,
                });
            }
            if let Some(biomes) = child(sec, b"biomes") {
                ensure!(biomes.id == 10, "biomes is not a compound");
                if let Some(p) = child(biomes, b"palette") {
                    out.push(Target {
                        section: i as u32,
                        kind: Kind::Biomes,
                        palette: p,
                        data: child(biomes, b"data"),
                        min_bits: 1,
                        values: 64,
                    });
                }
            }
        } else if let Some(p) = child(sec, b"Palette") {
            out.push(Target {
                section: i as u32,
                kind: Kind::LegacyBlocks,
                palette: p,
                data: child(sec, b"BlockStates"),
                min_bits: 4,
                values: 4096,
            });
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug)]
enum Packing {
    NonCrossing,
    Crossing,
}
fn bit_width(palette_len: usize, minimum: usize) -> usize {
    let required = (usize::BITS - palette_len.saturating_sub(1).leading_zeros()) as usize;
    required.max(minimum)
}
fn packing_for(longs: usize, values: usize, bits: usize) -> Result<Packing> {
    let no_cross = values.div_ceil(64 / bits);
    let crossing = values
        .checked_mul(bits)
        .ok_or_else(|| anyhow::anyhow!("packed palette size overflow"))?
        .div_ceil(64);
    match (longs == no_cross, longs == crossing) {
        (true, _) => Ok(Packing::NonCrossing),
        (false, true) => Ok(Packing::Crossing),
        _ => anyhow::bail!("unexpected packed palette long count"),
    }
}
fn word(bytes: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
}
fn write_word(bytes: &mut [u8], i: usize, value: u64) {
    bytes[i * 8..i * 8 + 8].copy_from_slice(&value.to_be_bytes());
}
fn get_index(bytes: &[u8], i: usize, bits: usize, packing: Packing) -> usize {
    let mask = (1u64 << bits) - 1;
    match packing {
        Packing::NonCrossing => {
            let per = 64 / bits;
            ((word(bytes, i / per) >> ((i % per) * bits)) & mask) as usize
        }
        Packing::Crossing => {
            let bit = i * bits;
            let w = bit / 64;
            let shift = bit % 64;
            let mut v = word(bytes, w) >> shift;
            if shift + bits > 64 {
                v |= word(bytes, w + 1) << (64 - shift);
            }
            (v & mask) as usize
        }
    }
}
fn put_index(bytes: &mut [u8], i: usize, bits: usize, packing: Packing, value: usize) {
    let mask = (1u64 << bits) - 1;
    match packing {
        Packing::NonCrossing => {
            let per = 64 / bits;
            let wi = i / per;
            let shift = (i % per) * bits;
            let v = (word(bytes, wi) & !(mask << shift)) | ((value as u64) << shift);
            write_word(bytes, wi, v);
        }
        Packing::Crossing => {
            let bit = i * bits;
            let wi = bit / 64;
            let shift = bit % 64;
            let v = (word(bytes, wi) & !(mask << shift))
                | (((value as u64) << shift) & (mask << shift));
            write_word(bytes, wi, v);
            if shift + bits > 64 {
                let spill = shift + bits - 64;
                let sm = (1u64 << spill) - 1;
                let v = (word(bytes, wi + 1) & !sm) | (((value as u64) >> (64 - shift)) & sm);
                write_word(bytes, wi + 1, v);
            }
        }
    }
}

struct Edit {
    range: Range<usize>,
    bytes: Vec<u8>,
}
fn palette_edits(
    raw: &[u8],
    t: &Target<'_>,
    inverse: Option<&Undo>,
    base_raw: Option<&[u8]>,
    base_target: Option<&Target<'_>>,
) -> Result<Option<(Vec<Edit>, Option<Undo>)>> {
    let expected_type = if matches!(t.kind, Kind::Biomes) {
        8
    } else {
        10
    };
    ensure!(
        t.palette.id == 9 && t.palette.list_type == expected_type,
        "unexpected palette list type"
    );
    let n = t.palette.items.len();
    ensure!(n > 0 && n <= u16::MAX as usize, "invalid palette size");
    if n == 1 {
        ensure!(
            t.data.is_none(),
            "single-entry palette unexpectedly has data"
        );
        return Ok(None);
    }
    let data = t
        .data
        .ok_or_else(|| anyhow::anyhow!("multi-entry palette has no data"))?;
    ensure!(data.id == 12, "palette data is not a long array");
    let value_range = data
        .array_values
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing long array bytes"))?
        .clone();
    ensure!(value_range.len() % 8 == 0, "misaligned packed palette data");
    let packed = &raw[value_range.clone()];
    let bits = bit_width(n, t.min_bits);
    ensure!((1..32).contains(&bits), "invalid palette width");
    let packing = packing_for(packed.len() / 8, t.values, bits)?;

    let canonical_to_original: Vec<u16> = if let Some(u) = inverse {
        ensure!(
            u.section == t.section && u.kind == t.kind as u8,
            "palette undo metadata does not match NBT"
        );
        match &u.order {
            UndoOrder::Explicit(order) => {
                ensure!(order.len() == n, "palette undo size does not match NBT");
                let mut seen = vec![false; n];
                for &old in order {
                    let old = old as usize;
                    ensure!(old < n && !seen[old], "invalid palette undo permutation");
                    seen[old] = true;
                }
                order.clone()
            }
            UndoOrder::FromBase => {
                let bt = base_target.context("palette undo requires the base MCA")?;
                let base_raw = base_raw.context("palette undo requires base NBT")?;
                ensure!(
                    bt.palette.items.len() == n && bt.palette.list_type == t.palette.list_type,
                    "base palette shape does not match undo metadata"
                );
                let mut order: Vec<usize> = (0..n).collect();
                order.sort_by(|&a, &b| {
                    base_raw[bt.palette.items[a].payload.clone()]
                        .cmp(&base_raw[bt.palette.items[b].payload.clone()])
                });
                for (canonical, &original) in order.iter().enumerate() {
                    ensure!(
                        raw[t.palette.items[canonical].payload.clone()]
                            == base_raw[bt.palette.items[original].payload.clone()],
                        "base palette values do not match canonical NBT"
                    );
                }
                order.into_iter().map(|x| x as u16).collect()
            }
        }
    } else {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| {
            raw[t.palette.items[a].payload.clone()].cmp(&raw[t.palette.items[b].payload.clone()])
        });
        order.into_iter().map(|x| x as u16).collect()
    };

    let mut source_to_dest = vec![0usize; n];
    if inverse.is_some() {
        for (canonical, &original) in canonical_to_original.iter().enumerate() {
            source_to_dest[canonical] = original as usize;
        }
    } else {
        for (canonical, &original) in canonical_to_original.iter().enumerate() {
            source_to_dest[original as usize] = canonical;
        }
    }
    let identity = canonical_to_original
        .iter()
        .enumerate()
        .all(|(i, &v)| i == v as usize);
    if inverse.is_none() && identity {
        for i in 0..t.values {
            ensure!(
                get_index(packed, i, bits, packing) < n,
                "palette data index out of range"
            );
        }
        return Ok(None);
    }

    let first = t.palette.items.first().unwrap().payload.start;
    let last = t.palette.items.last().unwrap().payload.end;
    let mut palette_bytes = Vec::with_capacity(last - first);
    if inverse.is_some() {
        let mut by_original = vec![0usize; n];
        for (canonical, &original) in canonical_to_original.iter().enumerate() {
            by_original[original as usize] = canonical;
        }
        for canonical in by_original {
            palette_bytes.extend_from_slice(&raw[t.palette.items[canonical].payload.clone()]);
        }
    } else {
        for &original in &canonical_to_original {
            palette_bytes
                .extend_from_slice(&raw[t.palette.items[original as usize].payload.clone()]);
        }
    }
    let mut remapped = packed.to_vec(); // keep unused high padding bits byte-exact
    for i in 0..t.values {
        let old = get_index(packed, i, bits, packing);
        ensure!(old < n, "palette data index out of range");
        put_index(&mut remapped, i, bits, packing, source_to_dest[old]);
    }
    let edits = vec![
        Edit {
            range: first..last,
            bytes: palette_bytes,
        },
        Edit {
            range: value_range,
            bytes: remapped,
        },
    ];
    ensure!(
        edits[0].range.end <= edits[1].range.start || edits[1].range.end <= edits[0].range.start,
        "overlapping palette fields"
    );
    let undo = if inverse.is_some() {
        None
    } else {
        let can_reuse_base =
            base_target.is_some_and(|bt| {
                bt.palette.items.len() == n
                    && bt.palette.list_type == t.palette.list_type
                    && bt.palette.items.iter().zip(&t.palette.items).all(|(a, b)| {
                        base_raw.unwrap()[a.payload.clone()] == raw[b.payload.clone()]
                    })
            });
        Some(Undo {
            section: t.section,
            kind: t.kind as u8,
            order: if can_reuse_base {
                UndoOrder::FromBase
            } else {
                UndoOrder::Explicit(canonical_to_original)
            },
        })
    };
    Ok(Some((edits, undo)))
}

fn parse_root(raw: &[u8]) -> Result<Tag> {
    let mut parser = Parser {
        bytes: raw,
        pos: 0,
        depth: 0,
        nodes_left: usize::MAX,
    };
    let root = parser.named()?;
    ensure!(parser.pos == raw.len(), "trailing bytes after chunk NBT");
    Ok(root)
}

fn apply(
    raw: &[u8],
    inverse: Option<&[Undo]>,
    base_raw: Option<&[u8]>,
) -> Result<(Vec<u8>, Vec<Undo>)> {
    let root = parse_root(raw)?;
    let current_targets = targets(&root)?;
    let base_root = base_raw.and_then(|b| parse_root(b).ok());
    let base_targets = base_root.as_ref().and_then(|r| targets(r).ok());
    let mut edits = Vec::<Edit>::new();
    let mut made = Vec::new();
    let mut undo_pos = 0;
    for t in &current_targets {
        let matching = inverse
            .and_then(|list| list.get(undo_pos))
            .filter(|u| u.section == t.section && u.kind == t.kind as u8);
        if inverse.is_some() && matching.is_none() {
            continue;
        }
        let bt = base_targets.as_ref().and_then(|items| {
            items
                .iter()
                .find(|x| x.section == t.section && x.kind as u8 == t.kind as u8)
        });
        if let Some((mut pair, info)) = palette_edits(raw, t, matching, base_raw, bt)? {
            edits.append(&mut pair);
            if let Some(info) = info {
                made.push(info);
            }
            if matching.is_some() {
                undo_pos += 1;
            }
        } else if matching.is_some() {
            anyhow::bail!("palette undo refers to an unchanged palette");
        }
    }
    if let Some(list) = inverse {
        ensure!(undo_pos == list.len(), "unused palette undo metadata");
    }
    edits.sort_by_key(|e| e.range.start);
    let mut output = Vec::with_capacity(raw.len());
    let mut cursor = 0;
    for e in edits {
        ensure!(
            e.range.start >= cursor && e.range.end <= raw.len(),
            "overlapping or out-of-range NBT edit"
        );
        output.extend_from_slice(&raw[cursor..e.range.start]);
        output.extend_from_slice(&e.bytes);
        cursor = e.range.end;
    }
    output.extend_from_slice(&raw[cursor..]);
    Ok((output, made))
}

/// Unsupported or malformed NBT is deliberately returned unchanged.
pub(super) fn stabilize(raw: &[u8], base_raw: Option<&[u8]>) -> (Vec<u8>, Vec<Undo>) {
    apply(raw, None, base_raw).unwrap_or_else(|_| (raw.to_vec(), Vec::new()))
}
pub(super) fn restore(raw: &[u8], undo: &[Undo], base_raw: Option<&[u8]>) -> Result<Vec<u8>> {
    if undo.is_empty() {
        return Ok(raw.to_vec());
    }
    Ok(apply(raw, Some(undo), base_raw)?.0)
}

fn bounded_root(raw: &[u8]) -> Option<Tag> {
    let mut parser = Parser {
        bytes: raw,
        pos: 0,
        depth: 0,
        nodes_left: 24_000,
    };
    let root = parser.named().ok()?;
    if parser.pos != raw.len() || root.id != 10 {
        return None;
    }
    Some(root)
}

pub(super) fn coordinates(raw: &[u8]) -> Option<(i32, i32)> {
    let root = bounded_root(raw)?;
    let level = child(&root, b"Level").unwrap_or(&root);
    let value = |name: &[u8]| {
        let mut tags = level.children.iter().filter(|t| t.name == name);
        let tag = tags.next()?;
        if tag.id != 3 || tags.next().is_some() {
            return None;
        }
        Some(i32::from_be_bytes(
            raw[tag.payload.clone()].try_into().ok()?,
        ))
    };
    Some((value(b"xPos")?, value(b"zPos")?))
}

// Ranges refer to the original NBT wire bytes.
pub(super) fn terrain_fields(raw: &[u8]) -> Option<Vec<super::fields::Field>> {
    use super::fields::{BIOMES, BLOCKS, Field, HEIGHTMAPS, LIGHT, PACKED, PALETTE};
    let root = bounded_root(raw)?;
    let sections = child(&root, b"sections")?;
    if sections.id != 9 || sections.list_type != 10 {
        return None;
    }
    let mut fields = Vec::new();
    for sec in &sections.items {
        for tag in &sec.children {
            let lane = match (tag.name.as_slice(), tag.id) {
                (b"BlockLight", 7) | (b"SkyLight", 7) => LIGHT,
                (b"biomes", 10) => BIOMES,
                (b"block_states", 10) => {
                    let Some(pal) = child(tag, b"palette").filter(|p| p.id == 9) else {
                        continue;
                    };
                    fields.push(Field {
                        range: pal.payload.clone(),
                        lane: PALETTE,
                    });
                    if let Some(range) = child(tag, b"data").and_then(|t| t.array_values.clone()) {
                        let bits = bit_width(pal.items.len(), 4);
                        let lane = if (4..=8).contains(&bits) {
                            BLOCKS + bits - 4
                        } else {
                            PACKED
                        };
                        fields.push(Field { range, lane });
                    }
                    continue;
                }
                _ => continue,
            };
            fields.push(Field {
                range: tag.payload.clone(),
                lane,
            });
        }
    }
    if fields.is_empty() || fields.len() > 4095 {
        return None;
    }
    if let Some(tag) = child(&root, b"Heightmaps").filter(|t| t.id == 10) {
        fields.push(Field {
            range: tag.payload.clone(),
            lane: HEIGHTMAPS,
        });
    }
    fields.sort_unstable_by_key(|field| field.range.start);
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named_start(out: &mut Vec<u8>, id: u8, name: &str) {
        out.push(id);
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
    }
    fn string_tag(out: &mut Vec<u8>, name: &str, value: &str) {
        named_start(out, 8, name);
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    fn packed_indices(
        values: &[usize],
        palette_len: usize,
        packing: Packing,
        padding: u8,
    ) -> Vec<u8> {
        let bits = bit_width(palette_len, 4);
        let longs = match packing {
            Packing::NonCrossing => values.len().div_ceil(64 / bits),
            Packing::Crossing => values.len().checked_mul(bits).unwrap().div_ceil(64),
        };
        let mut out = vec![padding; longs * 8];
        for (i, &v) in values.iter().enumerate() {
            put_index(&mut out, i, bits, packing, v);
        }
        out
    }
    fn chunk(order: &[usize], packing: Packing) -> (Vec<u8>, Vec<usize>) {
        chunk_offset(order, packing, 0)
    }
    fn chunk_offset(order: &[usize], packing: Packing, offset: usize) -> (Vec<u8>, Vec<usize>) {
        let n = order.len();
        let semantic_to_local: Vec<usize> = (0..n)
            .map(|semantic| order.iter().position(|&x| x == semantic).unwrap())
            .collect();
        let values: Vec<usize> = (0..4096)
            .map(|i| semantic_to_local[(i + offset) % n])
            .collect();
        let packed = packed_indices(&values, n, packing, 0xa5);
        let mut section = Vec::new();
        named_start(&mut section, 10, ""); // root compound
        named_start(&mut section, 9, "sections");
        section.push(10); // TAG_Compound list entries
        section.extend_from_slice(&1i32.to_be_bytes());
        // section compound item payload begins here
        named_start(&mut section, 10, "block_states");
        named_start(&mut section, 9, "palette");
        section.push(10);
        section.extend_from_slice(&(n as i32).to_be_bytes());
        for &semantic in order {
            let mut entry = Vec::new();
            let text = format!("minecraft:block_{semantic:02}");
            string_tag(&mut entry, "Name", &text);
            entry.push(0);
            section.extend_from_slice(&entry);
        }
        named_start(&mut section, 12, "data");
        section.extend_from_slice(&((packed.len() / 8) as i32).to_be_bytes());
        section.extend_from_slice(&packed);
        section.push(0); // block_states end
        section.push(0); // section end
        section.push(0); // root end
        (section, values)
    }

    #[test]
    fn palette_ordering_is_canonical_and_byte_reversible() -> Result<()> {
        for (n, packing) in [
            (2, Packing::NonCrossing),
            (17, Packing::NonCrossing),
            (17, Packing::Crossing),
        ] {
            let order_a: Vec<_> = (0..n).collect();
            let order_b: Vec<_> = (0..n).rev().collect();
            let (a, _) = chunk(&order_a, packing);
            let (b, _) = chunk(&order_b, packing);
            let (ca, ua) =
                apply(&a, None, None).unwrap_or_else(|e| panic!("forward A n={n}: {e:#}"));
            let (cb, ub) =
                apply(&b, None, None).unwrap_or_else(|e| panic!("forward B n={n}: {e:#}"));
            if ca != cb {
                let at = ca
                    .iter()
                    .zip(&cb)
                    .position(|(x, y)| x != y)
                    .unwrap_or(ca.len().min(cb.len()));
                panic!(
                    "canonical mismatch n={n} packing={packing:?} at={at} undo={ua:?}/{ub:?}: {:?} != {:?}",
                    &ca[at.saturating_sub(8)..(at + 16).min(ca.len())],
                    &cb[at.saturating_sub(8)..(at + 16).min(cb.len())]
                );
            }
            assert_eq!(restore(&ca, &ua, None)?, a);
            assert_eq!(restore(&cb, &ub, None)?, b);
            assert!(ua.is_empty()); // already canonical
            assert_eq!(ub.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn malformed_or_unsupported_nbt_is_left_untouched() {
        for data in [vec![], vec![10, 0, 0], b"not NBT".to_vec()] {
            let (stable, undo) = stabilize(&data, None);
            assert_eq!(stable, data);
            assert!(undo.is_empty());
        }
    }
}
