//! Per-region dictionaries of byte-exact terrain fields for chunks with no temporal base.
use super::{nbt, take};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, ops::Range};

// Lane numbers are part of the AMCP4 wire format.
pub(super) const LIGHT: usize = 0;
pub(super) const BIOMES: usize = 1;
pub(super) const PALETTE: usize = 2;
pub(super) const HEIGHTMAPS: usize = 3;
pub(super) const PACKED: usize = 4;
const MAX_NBT: usize = 8 << 20;

pub(super) struct Field {
    pub range: Range<usize>,
    pub lane: usize,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Plan {
    // A piece follows `gap` bytes of untouched NBT from shell.
    pieces: Vec<(u32, u8, u32)>,
    #[serde(
        serialize_with = "crate::region::write_bytes",
        deserialize_with = "crate::region::read_bytes"
    )]
    shell: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct FieldBytes(
    #[serde(
        serialize_with = "crate::region::write_bytes",
        deserialize_with = "crate::region::read_bytes"
    )]
    Vec<u8>,
);

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Pool {
    lanes: [Vec<FieldBytes>; PACKED + 1],
    // 当前帧在五个保留通道上各写一个零长度。按长度直接拒绝，绝不解码旧载荷。
    #[serde(deserialize_with = "empty_lanes")]
    reserved: [u64; 5],
}
#[derive(Default)]
pub(super) struct Builder {
    pub pool: Pool,
    index: HashMap<(u8, blake3::Hash), u32>,
    bytes: usize,
}

fn empty_lanes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u64; 5], D::Error> {
    let v = <[u64; 5]>::deserialize(d)?;
    if v != [0; 5] {
        return Err(serde::de::Error::custom("unsupported field pool lanes"));
    }
    Ok(v)
}

impl Builder {
    pub fn split(&mut self, raw: &[u8]) -> Option<Plan> {
        if self.bytes >= super::MAX_WIRE || self.index.len() >= 100_000 {
            return None;
        }
        let fields = nbt::terrain_fields(raw)?;
        // 写入前给壳、控制记录和新增字段预留保守预算。超限时仍可使用通用字节差分。
        if self.bytes + raw.len() * 2 + fields.len() * 128 > super::MAX_WIRE {
            return None;
        }
        self.bytes += fields.len() * 16;
        let mut shell = Vec::new();
        let mut pieces = Vec::with_capacity(fields.len());
        let mut end = 0;
        for field in fields {
            let lane = field.lane;
            let value = &raw[field.range.clone()];
            let items = &mut self.pool.lanes[lane];
            let key = (lane as u8, blake3::hash(value));
            let id = match self.index.get(&key) {
                Some(&id) if items[id as usize].0 == value => id,
                _ => {
                    let id = items.len() as u32;
                    self.bytes += value.len();
                    items.push(FieldBytes(value.to_vec()));
                    self.index.insert(key, id);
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
                .map(|field| &field.0)
                .context("invalid field reference")?;
            size = size
                .checked_add(value.len())
                .filter(|n| *n <= MAX_NBT)
                .context("oversized rebuilt NBT")?;
            out.extend_from_slice(take(&mut shell, gap as usize)?);
            out.extend_from_slice(value);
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
        pool.lanes[LIGHT].push(FieldBytes(vec![7; 8]));
        let plan = Plan {
            pieces: vec![(2, LIGHT as u8, 0)],
            shell: vec![0],
        };
        assert!(pool.join(plan).is_err());
    }

    #[test]
    fn reserved_pool_lanes_must_be_empty() {
        use bincode::Options;
        let encoding = bincode::DefaultOptions::new().with_varint_encoding();
        let mut wire = encoding.serialize(&Pool::default()).unwrap();
        assert_eq!(wire, [0; 10]); // 五个空字段池和五个必须为零的保留位。
        assert!(encoding.deserialize::<Pool>(&wire).is_ok());
        wire[5] = 1;
        assert!(encoding.deserialize::<Pool>(&wire).is_err());
    }
}
