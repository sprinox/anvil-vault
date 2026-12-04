//! 升级存档时，方块不变也可能整段更换调色板编号。映射只用来预测父 NBT，
//! 目标调色板、字段顺序、数组填充位仍以写盘字节为准。
use super::{Tag, bounded_root, unique};
use crate::region::spans::{self, Spans};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::Range};

const BLOCKS: usize = 4096;

#[derive(Serialize, Deserialize)]
pub(crate) struct Edit {
    offset: u32,       // 父 NBT 中 long[] 的首个数据字节，不含数组长度
    mapping: Vec<u16>, // 旧编号 -> 目标编号
}

impl Edit {
    pub(crate) fn wire_budget(&self) -> usize {
        12 + self.mapping.len() * 3
    }
}

// 只作为便宜的筛选。命中后会从有界 NBT 树读取真正的根 DataVersion。
fn version_hint(raw: &[u8]) -> Option<i32> {
    const MARKER: &[u8] = b"\x03\x00\x0bDataVersion";
    let start = memchr::memmem::rfind(raw, MARKER)? + MARKER.len();
    Some(i32::from_be_bytes(
        raw.get(start..start + 4)?.try_into().ok()?,
    ))
}

fn sections<'a>(raw: &[u8], root: &'a Tag) -> Option<BTreeMap<i8, (&'a Tag, Range<usize>)>> {
    let sections = unique(root, b"sections", 9)?;
    if sections.list_type != 10 || sections.items.len() > 256 {
        return None;
    }
    let mut by_y = BTreeMap::new();
    for sec in &sections.items {
        let Some(states) = unique(sec, b"block_states", 10) else {
            continue;
        };
        let Some(data) = unique(states, b"data", 12) else {
            continue;
        };
        let palette = unique(states, b"palette", 9)?;
        let y = raw[unique(sec, b"Y", 1)?.payload.start] as i8;
        if by_y
            .insert(y, (palette, data.array_values.clone()?))
            .is_some()
        {
            return None;
        }
    }
    Some(by_y)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct State<'a> {
    name: &'a [u8],
    properties: Vec<(&'a [u8], &'a [u8])>,
}
fn state<'a>(raw: &'a [u8], tag: &'a Tag) -> Option<State<'a>> {
    let name = &raw[unique(tag, b"Name", 8)?.payload.clone()];
    let mut properties = Vec::new();
    match tag.children.len() {
        1 => (),
        2 => {
            for p in &unique(tag, b"Properties", 10)?.children {
                if p.id != 8 {
                    return None;
                }
                properties.push((p.name.as_slice(), &raw[p.payload.clone()]));
            }
            properties.sort_unstable_by_key(|&(key, _)| key);
            if properties.windows(2).any(|p| p[0].0 == p[1].0) {
                return None;
            }
        }
        _ => return None,
    }
    Some(State { name, properties })
}

fn permutation(old: &[u8], a: &Tag, new: &[u8], b: &Tag) -> Option<Vec<u16>> {
    if a.list_type != 10
        || b.list_type != 10
        || !(2..=BLOCKS).contains(&a.items.len())
        || a.items.len() != b.items.len()
    {
        return None;
    }
    let mut target = BTreeMap::new();
    for (i, tag) in b.items.iter().enumerate() {
        if target.insert(state(new, tag)?, i as u16).is_some() {
            return None;
        }
    }
    // remove 同时检验一一对应，旧表有重复或两表的状态集合不同都会失败。
    let map: Vec<_> = a
        .items
        .iter()
        .map(|t| target.remove(&state(old, t)?))
        .collect::<Option<_>>()?;
    map.iter()
        .enumerate()
        .any(|(i, &v)| i != v as usize)
        .then_some(map)
}

fn packing(count: usize) -> Option<(usize, usize, usize)> {
    if !(2..=BLOCKS).contains(&count) {
        return None;
    }
    let bits = (count.next_power_of_two().ilog2() as usize).max(4);
    let per_word = 64 / bits;
    Some((bits, per_word, BLOCKS.div_ceil(per_word) * 8))
}

fn remap(data: &mut [u8], mapping: &[u16]) -> Option<()> {
    let (bits, per_word, bytes) = packing(mapping.len())?;
    if bytes != data.len() {
        return None;
    }
    let mask = (1 << bits) - 1;
    let mut remaining = BLOCKS;
    for word in data.as_chunks_mut::<8>().0 {
        let original = u64::from_be_bytes(*word);
        let mut changed = original;
        let used = remaining.min(per_word);
        for i in 0..used {
            let shift = i * bits;
            let id = (original >> shift) & mask;
            changed ^= (id ^ u64::from(*mapping.get(id as usize)?)) << shift;
        }
        *word = changed.to_be_bytes();
        remaining -= used;
    }
    Some(())
}

pub(crate) fn candidate(old: &[u8], new: &[u8]) -> Option<(Vec<Edit>, Spans)> {
    if version_hint(old)? >= version_hint(new)? {
        return None;
    }
    let a = bounded_root(old)?;
    let b = bounded_root(new)?;
    let version = |raw: &[u8], root: &Tag| {
        Some(i32::from_be_bytes(
            raw[unique(root, b"DataVersion", 3)?.payload.clone()]
                .try_into()
                .ok()?,
        ))
    };
    if version(old, &a)? >= version(new, &b)? {
        return None;
    }
    let target = sections(new, &b)?;
    let mut edits = Vec::new();
    let mut predicted = std::borrow::Cow::Borrowed(old);
    for (y, (p, src)) in sections(old, &a)? {
        let Some((q, dst)) = target.get(&y) else {
            continue;
        };
        if src.len() != dst.len()
            || old[src.clone()] == new[dst.clone()]
            || old[p.payload.clone()] == new[q.payload.clone()]
        {
            continue;
        }
        let Some(mapping) = permutation(old, p, new, q) else {
            continue;
        };
        if !packing(mapping.len()).is_some_and(|(_, _, bytes)| src.len() == bytes) {
            continue;
        }
        let mut array = old[src.clone()].to_vec();
        if remap(&mut array, &mapping).is_none() || array != new[dst.clone()] {
            continue;
        }
        edits.push(Edit {
            offset: src.start as u32,
            mapping,
        });
        predicted.to_mut()[src].copy_from_slice(&array);
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_unstable_by_key(|e| e.offset);
    Some((edits, spans::candidate(&predicted, new)?))
}

pub(crate) fn apply(base: &mut [u8], edits: &[Edit]) -> Result<()> {
    ensure!(
        (1..=256).contains(&edits.len()),
        "invalid palette edit count"
    );
    let mut previous_end = 0;
    for edit in edits {
        let (_, _, bytes) = packing(edit.mapping.len()).context("invalid palette size")?;
        let mut seen = vec![false; edit.mapping.len()];
        for &id in &edit.mapping {
            let entry = seen.get_mut(id as usize).context("invalid palette id")?;
            ensure!(!*entry, "duplicate palette id");
            *entry = true;
        }
        let start = edit.offset as usize;
        ensure!(start >= previous_end, "overlapping palette edits");
        let data = base
            .get_mut(start..)
            .and_then(|s| s.get_mut(..bytes))
            .context("invalid palette range")?;
        remap(data, &edit.mapping).context("invalid packed palette index")?;
        previous_end = start + bytes;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
