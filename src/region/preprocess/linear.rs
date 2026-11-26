//! A slot-ordered descriptor table and a separate lane for bytes outside live records.
use super::*;

const HEADER: usize = 8192;

#[derive(Serialize, Deserialize)]
pub(super) struct LinearLayout {
    header: Layout,
    descriptors: Vec<[u8; 5]>,
    residue: Layout,
}

fn xor_at(bytes: &mut [u8], prior: &[u8], start: usize) {
    if let Some(previous) = prior.get(start..) {
        for (byte, old) in bytes.iter_mut().zip(previous) {
            *byte ^= old;
        }
    }
}

fn descriptor(old: Option<&AnvilInput>, slot: usize) -> [u8; 5] {
    if let Some(region) = old
        && let Some(r) = &region.region.slots[slot]
    {
        return region.data[r.start - 5..r.start].try_into().unwrap();
    }
    [0; 5]
}

// Slots have already passed Region::ranges. Physical order can differ from slot order.
pub(super) fn gaps(slots: &[Option<Range<usize>>], size: usize) -> Vec<Range<usize>> {
    let mut occupied: Vec<_> = slots.iter().flatten().collect();
    occupied.sort_unstable_by_key(|r| r.start);
    let mut start = HEADER;
    let mut gaps = Vec::new();
    for r in occupied {
        if start < r.start - 5 {
            gaps.push(start..r.start - 5);
        }
        start = r.end;
    }
    if start < size {
        gaps.push(start..size);
    }
    gaps
}

impl LinearLayout {
    pub(super) fn pack(new: &AnvilInput, old: Option<&AnvilInput>, base: Option<&[u8]>) -> Self {
        let base = base.unwrap_or_default();
        let mut header = new.data[..HEADER].to_vec();
        xor_at(&mut header, base, 0);
        let mut descriptors = Vec::new();
        for (slot, r) in new.region.slots.iter().enumerate() {
            if let Some(r) = r {
                let mut desc = descriptor(old, slot);
                xor_at(&mut desc, new.data, r.start - 5);
                descriptors.push(desc);
            }
        }
        let mut residue = Vec::new();
        for gap in gaps(&new.region.slots, new.data.len()) {
            let offset = residue.len();
            residue.extend_from_slice(&new.region.template[gap.clone()]);
            xor_at(&mut residue[offset..], base, gap.start);
        }
        Self {
            header: Layout::pack(header),
            descriptors,
            residue: Layout::pack(residue),
        }
    }

    pub(super) fn unpack(
        self,
        size: usize,
        old: Option<&AnvilInput>,
        base: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        ensure!((HEADER..=MAX_MCA).contains(&size), "bad linear MCA size");
        let base = base.unwrap_or_default();
        let mut data = self.header.unpack(HEADER)?;
        xor_at(&mut data, base, 0);
        data.resize(size, 0);
        ensure!(
            self.descriptors.len() <= 1024,
            "too many linear descriptors"
        );
        let mut descriptors = self.descriptors.into_iter();
        for slot in 0..1024 {
            let entry = u32::from_be_bytes(data[slot * 4..slot * 4 + 4].try_into().unwrap());
            if entry == 0 {
                continue;
            }
            let start = usize::try_from((entry >> 8) as u64 * 4096)?;
            ensure!(start >= HEADER && start <= size - 5, "invalid slot offset");
            let mut desc = descriptors.next().context("missing linear descriptor")?;
            xor_at(&mut desc, &descriptor(old, slot), 0);
            data[start..start + 5].copy_from_slice(&desc);
        }
        ensure!(descriptors.next().is_none(), "trailing linear descriptors");
        let slots = Region::ranges(&data).context("invalid linear layout")?;
        let gaps = gaps(&slots, size);
        let residue = self.residue.unpack(gaps.iter().map(Range::len).sum())?;
        let mut bytes = residue.as_slice();
        for gap in gaps {
            let dest = &mut data[gap.clone()];
            dest.copy_from_slice(take(&mut bytes, dest.len())?);
            xor_at(dest, base, gap.start);
        }
        Ok(data)
    }
}
