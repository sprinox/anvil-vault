//! Experimental temporal patches over original, inflated Java NBT bytes.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
pub struct Spans {
    // For each copy: first consume `gap` literals, then copy `len` bytes at `old`.
    pub(crate) copies: Vec<(u32, u32, u32)>,
    pub(crate) literals: Vec<u8>,
}

impl Spans {
    pub fn apply(self, base: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut literals = self.literals.as_slice();
        let mut size = literals.len();
        for &(_, _, n) in &self.copies {
            size = size
                .checked_add(n as usize)
                .ok_or_else(|| anyhow::anyhow!("span size overflow"))?;
        }
        ensure!(size <= 8 * 1024 * 1024, "oversized chunk patch");
        out.reserve(size);
        for (gap, old, len) in self.copies {
            let (s, rest) = literals
                .split_at_checked(gap as usize)
                .ok_or_else(|| anyhow::anyhow!("invalid literal span"))?;
            let off = old as usize;
            let src = base
                .get(off..)
                .and_then(|s| s.get(..len as usize))
                .ok_or_else(|| anyhow::anyhow!("invalid copy span"))?;
            out.extend_from_slice(s);
            out.extend_from_slice(src);
            literals = rest;
        }
        out.extend_from_slice(literals);
        Ok(out)
    }
}

pub fn candidate(base: &[u8], new: &[u8]) -> Option<Spans> {
    let key = |d: &[u8], p: usize| -> Option<u64> {
        Some(u64::from_le_bytes(d.get(p..p + 8)?.try_into().ok()?))
    };
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
    for p in (0..base.len()).step_by(16) {
        if let Some(k) = key(base, p) {
            index.entry(k).or_default().push(p);
        }
    }
    let mut patch = Spans {
        copies: Vec::new(),
        literals: Vec::new(),
    };
    let mut end = 0;
    for p in 0..new.len() {
        if p < end {
            continue;
        }
        let Some(k) = key(new, p) else { break };
        let Some(hits) = index.get(&k) else { continue };
        let i = hits.partition_point(|&off| off < p);
        let mut best = (0, 0, 0);
        for &off in &hits[i.saturating_sub(1)..(i + 1).min(hits.len())] {
            let back = base[..off]
                .iter()
                .rev()
                .zip(new[end..p].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let more = base[off + 8..]
                .iter()
                .zip(&new[p + 8..])
                .take_while(|(a, b)| a == b)
                .count();
            let len = back + 8 + more;
            if len > best.2 {
                best = (p - back, off - back, len);
            }
        }
        let (start, off, len) = best;
        if len >= 16 {
            patch.literals.extend_from_slice(&new[end..start]);
            patch
                .copies
                .push(((start - end) as u32, off as u32, len as u32));
            end = start + len;
        }
    }
    patch.literals.extend_from_slice(&new[end..]);
    (!patch.copies.is_empty()).then_some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifted_and_reordered_bytes_roundtrip() {
        let base: Vec<u8> = (0..160).collect();
        let new = [&base[80..], b"insert", &base[..64], &base[128..], b"tail"].concat();
        let patch = candidate(&base, &new).unwrap();
        assert!(patch.copies.len() >= 2);
        assert_eq!(patch.apply(&base).unwrap(), new);
        assert!(candidate(&base, b"short").is_none());
    }

    #[test]
    fn rejects_bad_copy_offsets_and_literal_counts() {
        for copies in [vec![(1, 0, 1)], vec![(0, 4, 1)], vec![(0, 0, u32::MAX)]] {
            assert!(
                Spans {
                    copies,
                    literals: Vec::new()
                }
                .apply(b"abc")
                .is_err()
            );
        }
    }
}
