//! Per-region dictionaries of byte-exact terrain fields for chunks with no temporal base.
use super::{palette, take};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, ops::Range};

// Lane numbers are part of the AMCP4 wire format.
pub(super) const LIGHT: usize = 0;
pub(super) const BIOMES: usize = 1;
pub(super) const PALETTE: usize = 2;
pub(super) const HEIGHTMAPS: usize = 3;
pub(super) const PACKED: usize = 4;
pub(super) const BLOCKS: usize = 5; // lanes 5..=9 carry 4..=8 bit block indices
const LANES: usize = BLOCKS + 5;
const MAX_NBT: usize = 8 << 20;

pub(super) struct Field {
    pub range: Range<usize>,
    pub lane: usize,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Plan {
    // A piece follows `gap` bytes of untouched NBT from shell.
    pieces: Vec<(u32, u8, u32)>,
    shell: Vec<u8>,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Pool {
    lanes: [Vec<Vec<u8>>; LANES],
}
#[derive(Default)]
pub(super) struct Builder {
    pub pool: Pool,
    index: HashMap<(u8, blake3::Hash), u32>,
    bytes: usize,
}

// Expand the padded big-endian long array to one local palette index per cell.
// XOR each XZ layer with the layer below. Nonzero unused bits stay on the raw path.
fn layers(raw: &[u8], bits: usize) -> Option<Vec<u8>> {
    let per_word = 64 / bits;
    if raw.len() != 4096usize.div_ceil(per_word) * 8 {
        return None;
    }
    let mut cells = Vec::with_capacity(4096);
    for &bytes in raw.as_chunks::<8>().0 {
        let mut word = u64::from_be_bytes(bytes);
        for _ in 0..per_word.min(4096 - cells.len()) {
            cells.push((word & ((1 << bits) - 1)) as u8);
            word >>= bits;
        }
        if word != 0 {
            return None;
        }
    }
    for i in (256..4096).rev() {
        cells[i] ^= cells[i - 256];
    }
    Some(cells)
}
fn append_words(cells: &[u8], bits: usize, out: &mut Vec<u8>) -> Result<()> {
    ensure!(cells.len() == 4096, "invalid block index count");
    let mut layer = [0u8; 256];
    let mut i = 0;
    for group in cells.chunks(64 / bits) {
        let mut word = 0u64;
        for (j, &delta) in group.iter().enumerate() {
            layer[i % 256] ^= delta;
            let value = u64::from(layer[i % 256]);
            ensure!(value < 1 << bits, "invalid block index width");
            word |= value << (j * bits);
            i += 1;
        }
        out.extend_from_slice(&word.to_be_bytes());
    }
    Ok(())
}

impl Builder {
    pub fn split(&mut self, raw: &[u8], dedup: bool, predict_layers: bool) -> Option<Plan> {
        if self.bytes >= super::MAX_WIRE || self.index.len() >= 100_000 {
            return None;
        }
        let fields = palette::terrain_fields(raw)?;
        // Each packed word array expands by at most 2x. Charge shell, control
        // records and the maximum size of new pool entries before mutating the pool.
        if self.bytes + raw.len() * 2 + fields.len() * 128 > super::MAX_WIRE {
            return None;
        }
        self.bytes += fields.len() * 16;
        let mut shell = Vec::new();
        let mut pieces = Vec::with_capacity(fields.len());
        let mut end = 0;
        for field in fields {
            let mut lane = field.lane;
            let value = &raw[field.range.clone()];
            let encoded = if predict_layers && lane >= BLOCKS {
                layers(value, 4 + lane - BLOCKS)
            } else {
                None
            };
            if lane >= BLOCKS && encoded.is_none() {
                lane = PACKED;
            }
            let value = encoded.as_deref().unwrap_or(value);
            let items = &mut self.pool.lanes[lane];
            let key = dedup.then(|| (lane as u8, blake3::hash(value)));
            let id = match key.as_ref().and_then(|k| self.index.get(k)) {
                Some(&id) if items[id as usize] == value => id,
                _ => {
                    let id = items.len() as u32;
                    self.bytes += value.len();
                    items.push(value.to_vec());
                    if let Some(key) = key {
                        self.index.insert(key, id);
                    }
                    id
                }
            };
            shell.extend_from_slice(&raw[end..field.range.start]);
            pieces.push(((field.range.start - end) as u32, lane as u8, id));
            end = field.range.end;
        }
        shell.extend_from_slice(&raw[end..]);
        self.bytes += shell.len();
        Some(Plan { pieces, shell })
    }
}
impl Pool {
    pub fn join(&self, plan: Plan) -> Result<Vec<u8>> {
        ensure!(
            plan.shell.len() <= MAX_NBT && plan.pieces.len() <= 4096,
            "oversized field plan"
        );
        let mut shell = plan.shell.as_slice();
        let mut out = Vec::new();
        let mut size = shell.len();
        for (gap, kind, id) in plan.pieces {
            let lane = usize::from(kind);
            let value = self
                .lanes
                .get(lane)
                .and_then(|v| v.get(id as usize))
                .context("invalid field reference")?;
            let len = if lane < BLOCKS {
                value.len()
            } else {
                4096usize.div_ceil(64 / (4 + lane - BLOCKS)) * 8
            };
            size = size
                .checked_add(len)
                .filter(|n| *n <= MAX_NBT)
                .context("oversized rebuilt NBT")?;
            out.extend_from_slice(take(&mut shell, gap as usize)?);
            if lane < BLOCKS {
                out.extend_from_slice(value)
            } else {
                append_words(value, 4 + lane - BLOCKS, &mut out)?;
            }
        }
        out.extend_from_slice(shell);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_pool_entry_or_out_of_range_gap_is_rejected() {
        let pool = Pool::default();
        for (lane, id) in [(u8::MAX, 0), (0, 5)] {
            let plan = Plan {
                pieces: vec![(0, lane, id)],
                shell: Vec::new(),
            };
            assert!(pool.join(plan).is_err());
        }
        let mut pool = pool;
        pool.lanes[LIGHT].push(vec![7; 8]);
        let plan = Plan {
            pieces: vec![(2, LIGHT as u8, 0)],
            shell: vec![0],
        };
        assert!(pool.join(plan).is_err());
    }

    #[test]
    fn layer_roundtrips_all_widths_and_refuses_dirty_padding() {
        for bits in 4..=8 {
            let n = 4096usize.div_ceil(64 / bits) * 8;
            let cells: Vec<_> = (0..4096)
                .map(|i| (((i * 37) ^ (i >> 3)) & ((1 << bits) - 1)) as u8)
                .collect();
            let mut words = Vec::new();
            append_words(&cells, bits, &mut words).unwrap();
            assert_eq!(words.len(), n);
            assert_eq!(layers(&words, bits).unwrap(), cells);
            if 64 % bits != 0 {
                words[0] |= 128;
                assert!(layers(&words, bits).is_none());
            }
        }
    }
}
