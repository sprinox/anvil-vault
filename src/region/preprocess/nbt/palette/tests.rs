use super::*;
use crate::region::{deflate, pack, unpack};

fn put_string(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
}
fn tag(out: &mut Vec<u8>, kind: u8, name: &str) {
    out.push(kind);
    put_string(out, name);
}
fn string_tag(out: &mut Vec<u8>, name: &str, value: &str) {
    tag(out, 8, name);
    put_string(out, value);
}

// 17 个状态需要 5 bit，每个 long 留 4 个高位，末字还有 8 个未使用的索引位置。
fn chunk(version: i32, rotate: bool, corrupt_padding: bool) -> Vec<u8> {
    let mut raw = b"\x0a\0\0".to_vec();
    tag(&mut raw, 3, "DataVersion");
    raw.extend_from_slice(&version.to_be_bytes());
    tag(&mut raw, 9, "sections");
    raw.extend_from_slice(b"\x0a\0\0\0\x02");
    for y in if rotate { [3i8, -4] } else { [-4, 3] } {
        tag(&mut raw, 1, "Y");
        raw.push(y as u8);
        tag(&mut raw, 10, "block_states");
        tag(&mut raw, 9, "palette");
        raw.extend_from_slice(b"\x0a\0\0\0\x11");
        for id in 0..17 {
            let variant = ((id + if rotate { 16 } else { 0 }) % 17).to_string();
            string_tag(&mut raw, "Name", "minecraft:test");
            tag(&mut raw, 10, "Properties");
            if rotate {
                string_tag(&mut raw, "axis", "x");
            }
            string_tag(&mut raw, "variant", &variant);
            if !rotate {
                string_tag(&mut raw, "axis", "x");
            }
            raw.extend_from_slice(&[0, 0]);
        }
        tag(&mut raw, 12, "data");
        raw.extend_from_slice(&342i32.to_be_bytes());
        let mut seed = u32::from(y as u8) + 1981;
        for word in 0..342 {
            let mut bits = u64::MAX;
            for index in 0..12 {
                if word * 12 + index >= BLOCKS {
                    break;
                }
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let id = (seed % 17 + u32::from(rotate)) % 17;
                let shift = index * 5;
                bits = (bits & !(31u64 << shift)) | (u64::from(id) << shift);
            }
            if word == 341 && corrupt_padding {
                bits ^= 1 << 63;
            }
            raw.extend_from_slice(&bits.to_be_bytes());
        }
        raw.extend_from_slice(&[0, 0]);
    }
    raw.push(0);
    raw
}

fn region(nbt: &[u8]) -> Result<Vec<u8>> {
    let z = deflate(nbt, 6)?;
    let count = (z.len() + 5).div_ceil(4096);
    let mut raw = vec![0; 8192 + count * 4096];
    raw[..4].copy_from_slice(&(0x200 | count as u32).to_be_bytes());
    raw[8192..8196].copy_from_slice(&((z.len() + 1) as u32).to_be_bytes());
    raw[8196] = 2;
    raw[8197..8197 + z.len()].copy_from_slice(&z);
    Ok(raw)
}

#[test]
fn upgraded_sections_follow_y_and_keep_every_padding_bit() -> Result<()> {
    let old = chunk(3955, false, false);
    let new = chunk(4790, true, false);
    let (edits, spans) = candidate(&old, &new).unwrap();
    assert_eq!(edits.len(), 2);
    let mut predicted = old.clone();
    apply(&mut predicted, &edits)?;
    assert_eq!(spans.apply(&predicted)?, new);
    assert!(candidate(&old, &chunk(3955, true, false)).is_none());
    assert!(candidate(&old, &chunk(4790, true, true)).is_none());
    assert!(candidate(&old, &new[..new.len() - 1]).is_none());

    let parent = region(&old)?;
    let target = region(&new)?;
    let mut wire = pack(&target, Some(&parent), 1)?;
    assert!(wire.starts_with(b"AMCP6"));
    assert_eq!(unpack(&wire, Some(&parent))?, target);
    wire[..5].copy_from_slice(b"AMCP5");
    assert!(
        unpack(&wire, Some(&parent))
            .unwrap_err()
            .to_string()
            .contains("palette control")
    );
    Ok(())
}

#[test]
fn malformed_maps_and_out_of_range_packed_ids_are_rejected() {
    let edit = |offset, mapping| Edit { offset, mapping };
    let mut base = vec![0; 8192];
    for bad in [
        vec![edit(0, vec![])],
        vec![edit(0, vec![0, 0])],
        vec![edit(0, vec![2, 0])],
        vec![edit(u32::MAX, vec![1, 0])],
        vec![edit(0, vec![1, 0]), edit(8, vec![1, 0])],
    ] {
        assert!(apply(&mut base, &bad).is_err());
    }
    base.fill(0xff);
    assert!(apply(&mut base, &[edit(0, vec![1, 0])]).is_err());
}
