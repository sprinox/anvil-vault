//! 在活跃槽之外识别完整的旧流。描述符、残缺流与其余间隙仍由物理布局保存。
use super::*;

#[derive(Serialize, Deserialize)]
pub(super) struct Stale {
    pub(super) sector: u32,
    slot: u16,
    level: u8,
    raw_size: u32,
    #[serde(
        serialize_with = "crate::region::write_bytes",
        deserialize_with = "crate::region::read_bytes"
    )]
    delta: Vec<u8>,
}

fn payload_range(data: &[u8], start: usize, end: usize) -> Option<Range<usize>> {
    let header = data.get(start..end)?.get(..5)?;
    let len = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
    let stop = start.checked_add(4)?.checked_add(len)?;
    (header[4] == 2 && len > 1 && len <= 255 * 4096 - 4 && stop <= end).then_some(start + 5..stop)
}

// 父文件越过 EOF 后的预测字节是零，与 LinearLayout 的 XOR 规则一致。
fn parent_prefix<'a>(base: &'a [u8], range: &Range<usize>) -> &'a [u8] {
    base.get(range.start..range.end.min(base.len()))
        .unwrap_or_default()
}
fn matches_placeholder(payload: &[u8], previous: &[u8]) -> bool {
    payload.starts_with(previous) && payload[previous.len()..].iter().all(|&b| b == 0)
}

#[derive(Default)]
pub(super) struct Collected {
    pub(super) records: Vec<Stale>,
    // 独立帧才需要这些区间，用于比较保留实体残留原字节的帧大小。
    pub(super) independent_entities: Vec<Range<usize>>,
}

pub(super) fn collect(region: &mut AnvilInput, base: Option<&[u8]>) -> Collected {
    let mut result = Collected::default();
    for gap in linear::gaps(&region.region.slots, region.data.len()) {
        let mut sector = gap.start.div_ceil(4096);
        while sector * 4096 < gap.end {
            let start = sector * 4096;
            sector += 1;
            let Some(range) = payload_range(region.data, start, gap.end) else {
                continue;
            };
            let previous = parent_prefix(base.unwrap_or_default(), &range);
            if base.is_some() && matches_placeholder(&region.data[range.clone()], previous) {
                // 物理差分已经全零，连解压和配方试算都省下。
                sector = range.end.div_ceil(4096);
                continue;
            }
            let Some((level, raw)) = exact_recipe(&region.data[range.clone()]) else {
                continue;
            };
            let Some(pos) = nbt::coordinates(&raw, true) else {
                continue;
            };
            let slot = pos.slot();
            let Some((2, live)) = region.payload(slot) else {
                continue;
            };
            let Some(live_nbt) = inflate(live) else {
                continue;
            };
            if nbt::coordinates(&live_nbt, true) != Some(pos) {
                continue;
            }
            let delta = zstd::bulk::Compressor::with_dictionary(3, &live_nbt)
                .and_then(|mut c| c.compress(&raw));
            let Ok(delta) = delta else { continue };
            if delta.len() + 24 >= range.len() {
                continue;
            }
            result.records.push(Stale {
                sector: (start / 4096) as u32,
                slot: slot as u16,
                level,
                raw_size: raw.len() as u32,
                delta,
            });
            sector = range.end.div_ceil(4096);
            if base.is_none() && matches!(pos, nbt::Coordinates::Entity(..)) {
                result.independent_entities.push(range.clone());
            }
            let dest = &mut region.gaps.to_mut()[range];
            dest[..previous.len()].copy_from_slice(previous);
            dest[previous.len()..].fill(0);
        }
    }
    result
}

pub(super) fn restore(
    data: &mut [u8],
    records: Vec<Stale>,
    parent: Option<&[u8]>,
    allow_entities: bool,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let slots = Region::ranges(data).context("invalid stale record layout")?;
    let gaps = linear::gaps(&slots, data.len());
    let mut gaps = gaps.iter().peekable();
    let mut previous_end = 8192;
    for r in records {
        let start = usize::try_from(r.sector)?
            .checked_mul(4096)
            .context("invalid stale sector")?;
        ensure!(
            start >= previous_end && r.level <= 9 && r.raw_size <= 8 << 20,
            "invalid stale record"
        );
        while gaps.next_if(|gap| gap.end <= start).is_some() {}
        let gap = gaps
            .peek()
            .filter(|gap| gap.contains(&start))
            .context("stale record outside gap")?;
        let range = payload_range(data, start, gap.end).context("invalid stale payload")?;
        ensure!(
            r.delta.len() < range.len()
                && matches_placeholder(
                    &data[range.clone()],
                    parent_prefix(parent.unwrap_or_default(), &range)
                ),
            "invalid stale residual"
        );
        let live = slots
            .get(r.slot as usize)
            .and_then(Option::as_ref)
            .context("missing live slot")?;
        ensure!(data[live.start - 1] == 2, "invalid live codec");
        let base = inflate(&data[live.clone()]).context("invalid live stream")?;
        let raw = zstd::bulk::Decompressor::with_dictionary(&base)?
            .decompress(&r.delta, r.raw_size as usize)?;
        let pos = nbt::coordinates(&base, allow_entities).context("invalid live coordinates")?;
        ensure!(
            raw.len() == r.raw_size as usize
                && pos.slot() == r.slot as usize
                && nbt::coordinates(&raw, allow_entities) == Some(pos),
            "invalid stale prediction"
        );
        let compressed = crate::region::restore_zlib(&raw, r.level)?;
        ensure!(compressed.len() == range.len(), "stale length mismatch");
        previous_end = range.end;
        data[range].copy_from_slice(&compressed);
    }
    Ok(())
}
