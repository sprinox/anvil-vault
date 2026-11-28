//! Fixed-width edits to named NBT longs. Verify every other byte before taking this path.
use super::*;
const TAGS: [&[u8]; 2] = [b"\x04\x00\x0aLastUpdate", b"\x04\x00\x0dInhabitedTime"];

#[derive(Serialize, Deserialize)]
pub(crate) struct TimeEdit {
    offset: u32,
    delta: i64,
}

fn tag_at(raw: &[u8], offset: usize) -> Option<usize> {
    TAGS.iter()
        .position(|tag| raw.get(..offset).is_some_and(|s| s.ends_with(tag)))
}
fn long(raw: &[u8], offset: usize) -> Option<i64> {
    Some(i64::from_be_bytes(
        raw.get(offset..)?.get(..8)?.try_into().ok()?,
    ))
}

pub(crate) fn detect(base: &[u8], new: &[u8]) -> Option<Vec<TimeEdit>> {
    if base.len() != new.len() || base.first() != Some(&10) {
        return None;
    }
    let mut edits = Vec::new();
    let mut seen = [false; 2];
    let mut cursor = 0;
    while cursor < base.len() {
        let first = cursor + byte_scan::prefix(&base[cursor..], &new[cursor..]);
        if first == base.len() {
            break;
        }
        let (offset, tag) = (cursor.max(first.saturating_sub(7))..=first)
            .find_map(|i| tag_at(base, i).map(|tag| (i, tag)))?;
        if seen[tag] {
            return None;
        }
        seen[tag] = true;
        edits.push(TimeEdit {
            offset: offset as u32,
            delta: long(new, offset)?.wrapping_sub(long(base, offset)?),
        });
        cursor = offset + 8;
    }
    (!edits.is_empty()).then_some(edits)
}

pub(crate) fn apply(base: &mut [u8], edits: &[TimeEdit]) -> Result<()> {
    ensure!((1..=2).contains(&edits.len()), "invalid time edits");
    let mut upper = base.len();
    let mut seen = [false; 2];
    // Recognize each marker in the original base, even if opaque NBT data contains
    // a second marker whose name overlaps an earlier edited word.
    for e in edits.iter().rev() {
        let i = e.offset as usize;
        let tag = tag_at(base, i).context("invalid time tag")?;
        ensure!(
            upper.checked_sub(i).is_some_and(|space| space >= 8) && !seen[tag],
            "overlapping or duplicate time edits"
        );
        let value = long(base, i)
            .context("truncated time tag")?
            .wrapping_add(e.delta);
        seen[tag] = true;
        upper = i;
        base[i..i + 8].copy_from_slice(&value.to_be_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_bytes_inside_another_edit_are_read_from_the_base() -> Result<()> {
        let mut base = vec![10];
        base.extend(TAGS[0]);
        let first = base.len();
        base.extend([0; 5]);
        base.extend(TAGS[1]);
        let second = base.len();
        base.extend([0; 8]);
        let mut target = base.clone();
        target[first + 7] ^= 1;
        target[second + 7] ^= 1;
        let edits = detect(&base, &target).unwrap();
        apply(&mut base, &edits)?;
        assert_eq!(base, target);
        Ok(())
    }
}
