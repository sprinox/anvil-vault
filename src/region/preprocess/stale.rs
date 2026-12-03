//! Lossless predictions for old zlib streams left outside the active slot table.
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

fn slot_for((x, z): (i32, i32)) -> usize {
    (x.rem_euclid(32) + 32 * z.rem_euclid(32)) as usize
}

pub(super) fn collect(region: &mut AnvilInput) -> Vec<Stale> {
    let mut records = Vec::new();
    for gap in linear::gaps(&region.region.slots, region.data.len()) {
        let mut sector = gap.start.div_ceil(4096);
        while sector * 4096 < gap.end {
            let start = sector * 4096;
            sector += 1;
            let Some(range) = payload_range(region.data, start, gap.end) else {
                continue;
            };
            let Some((level, raw)) = exact_recipe(&region.data[range.clone()]) else {
                continue;
            };
            let Some(pos) = nbt::coordinates(&raw) else {
                continue;
            };
            let slot = slot_for(pos);
            let Some((2, live)) = region.payload(slot) else {
                continue;
            };
            let Some(base) = inflate(live) else { continue };
            if nbt::coordinates(&base) != Some(pos) {
                continue;
            }
            let delta = zstd::bulk::Compressor::with_dictionary(3, &base)
                .and_then(|mut c| c.compress(&raw));
            let Ok(delta) = delta else { continue };
            if delta.len() + 24 >= range.len() {
                continue;
            }
            records.push(Stale {
                sector: (start / 4096) as u32,
                slot: slot as u16,
                level,
                raw_size: raw.len() as u32,
                delta,
            });
            sector = range.end.div_ceil(4096);
            region.gaps.to_mut()[range].fill(0);
        }
    }
    records
}

pub(super) fn restore(data: &mut [u8], records: Vec<Stale>) -> Result<()> {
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
            r.delta.len() < range.len() && data[range.clone()].iter().all(|&b| b == 0),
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
        let pos = nbt::coordinates(&base).context("invalid live coordinates")?;
        ensure!(
            raw.len() == r.raw_size as usize
                && slot_for(pos) == r.slot as usize
                && nbt::coordinates(&raw) == Some(pos),
            "invalid stale prediction"
        );
        let compressed = crate::region::restore_zlib(&raw, r.level)?;
        ensure!(compressed.len() == range.len(), "stale length mismatch");
        previous_end = range.end;
        data[range].copy_from_slice(&compressed);
    }
    Ok(())
}
