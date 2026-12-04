//! 跨父文件尾的占位和实体坐标都改变了解码规则，用真实扇区布局锁住这两条路径。
use super::*;

fn chunk(entity: bool, changed: bool) -> Vec<u8> {
    let mut raw = b"\x0a\0\0".to_vec();
    if entity {
        raw.extend_from_slice(b"\x0b\0\x08Position\0\0\0\x02");
        raw.extend_from_slice(&(-33i32).to_be_bytes());
        raw.extend_from_slice(&(-1i32).to_be_bytes());
        raw.extend_from_slice(b"\x09\0\x08Entities\x0a\0\0\0\0");
    } else {
        raw.extend_from_slice(b"\x03\0\x04xPos");
        raw.extend_from_slice(&(-33i32).to_be_bytes());
        raw.extend_from_slice(b"\x03\0\x04zPos");
        raw.extend_from_slice(&(-1i32).to_be_bytes());
    }
    raw.extend_from_slice(b"\x07\0\x04blob");
    raw.extend_from_slice(&1024i32.to_be_bytes());
    let mut seed = 359u32;
    for i in 0..1024 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        raw.push((seed as u8) ^ u8::from(changed && i == 55));
    }
    raw.push(0);
    raw
}

fn fixture(live_entity: bool, old_entity: bool) -> Result<(Vec<u8>, Range<usize>)> {
    let mut region = vec![0; 10 * 4096 + 19];
    let slot = 1023 * 4;
    region[slot..slot + 4].copy_from_slice(&0x201u32.to_be_bytes());
    let mut stale = 0..0;
    for (sector, bytes) in [(2, chunk(live_entity, true)), (3, chunk(old_entity, false))] {
        let z = deflate(&bytes, 6)?;
        let start = sector * 4096;
        region[start..start + 4].copy_from_slice(&((z.len() + 1) as u32).to_be_bytes());
        region[start + 4] = 2;
        stale = start + 5..start + 5 + z.len();
        region[stale.clone()].copy_from_slice(&z);
    }
    *region.last_mut().unwrap() = 0xcb;
    Ok((region, stale))
}

#[test]
fn stale_copies_only_changed_payloads_and_checks_parent_eof() -> Result<()> {
    let (raw, range) = fixture(true, true)?;
    let mut same = raw.clone();
    same[4096] = 1;
    let mut parsed = AnvilInput::new(&raw).unwrap();
    assert!(stale::collect(&mut parsed, Some(&same)).records.is_empty());
    assert!(matches!(parsed.gaps, std::borrow::Cow::Borrowed(_)));
    assert_eq!(unpack(&pack(&raw, Some(&same), 1)?, Some(&same))?, raw);

    for end in [range.start - 10, range.start + 128, raw.len()] {
        let mut parent = raw[..end].to_vec();
        if let Some(overlap) = parent.get_mut(range.start..) {
            overlap.fill(0xe1);
        }
        let mut parsed = AnvilInput::new(&raw).unwrap();
        let records = stale::collect(&mut parsed, Some(&parent)).records;
        assert_eq!(records.len(), 1);
        for pos in range.clone() {
            assert_eq!(parsed.gaps[pos], parent.get(pos).copied().unwrap_or(0));
        }
        let mut damaged = parsed.gaps.into_owned();
        damaged[range.start] ^= 0x80;
        assert!(
            stale::restore(&mut damaged, records, Some(&parent), true)
                .unwrap_err()
                .to_string()
                .contains("residual")
        );
        let mut wire = pack(&raw, Some(&parent), 1)?;
        assert!(wire.starts_with(PREDICTIVE_MAGIC));
        assert_eq!(unpack(&wire, Some(&parent))?, raw);
        assert!(unpack(&wire, Some(&same)).is_err());
        wire[..5].copy_from_slice(EXPERIMENT_MAGIC);
        assert!(
            unpack(&wire, Some(&parent))
                .unwrap_err()
                .to_string()
                .contains("stale record table")
        );
    }
    Ok(())
}

#[test]
fn independent_entity_compares_both_encodings_and_preserves_legacy_terrain() -> Result<()> {
    use crate::codec::{CompressionMode, Frame as Outer, Options};
    let (raw, _) = fixture(true, true)?;
    let choices = pack_candidates(&raw, None, 1)?;
    assert!(choices.primary.starts_with(PREDICTIVE_MAGIC));
    let plain = choices.alternative.unwrap();
    assert!(plain.starts_with(LINEAR_MAGIC));
    assert_eq!(unpack(&plain, None)?, raw);
    assert_eq!(unpack(&choices.primary, None)?, raw);
    let cmp = |wire: &[u8]| zstd::bulk::compress(wire, 16).map(|v| v.len());
    let selected = Outer::region(&raw, Options::default(), None)?;
    assert_eq!(
        selected.bytes.len(),
        cmp(&plain)?.min(cmp(&choices.primary)?)
    );
    assert_eq!(selected.decode(raw.len())?, raw);
    let lzma = Outer::region(
        &raw,
        Options {
            mode: CompressionMode::Lzma2,
            ..Options::default()
        },
        None,
    )?;
    assert_eq!(lzma.decode(raw.len())?, raw);
    let mut bad = choices.primary;
    bad[..5].copy_from_slice(EXPERIMENT_MAGIC);
    assert!(unpack(&bad, None).is_err());

    // 两种坐标即使对应同一物理槽也不能混用，老地形残留仍遵循 AMCP5。
    for entity in [false, true] {
        let (mixed, _) = fixture(entity, !entity)?;
        assert!(
            stale::collect(&mut AnvilInput::new(&mixed).unwrap(), None)
                .records
                .is_empty()
        );
    }
    let (terrain, _) = fixture(false, false)?;
    let legacy = pack_candidates(&terrain, None, 1)?;
    assert!(legacy.primary.starts_with(EXPERIMENT_MAGIC) && legacy.alternative.is_none());
    assert_eq!(unpack(&legacy.primary, None)?, terrain);
    // 排序/越界和最终哈希分别检查，即使外层完整也拒绝坏记录。
    let mut frame: Frame = bincode::DefaultOptions::new()
        .with_varint_encoding()
        .deserialize(&legacy.primary[5..])?;
    let Body::Experimental(_, _, _, records) = &mut frame.body else {
        unreachable!()
    };
    records[0].sector = 2;
    assert!(unpack(&serialize(&frame, false)?, None).is_err());
    let Body::Experimental(_, _, _, records) = &mut frame.body else {
        unreachable!()
    };
    records[0].sector = 3;
    frame.digest[0] ^= 1;
    assert!(
        unpack(&serialize(&frame, false)?, None)
            .unwrap_err()
            .to_string()
            .contains("checksum")
    );
    Ok(())
}
