//! 查找两端连续相同的字节，不对摘要、字节顺序或输入对齐作任何假设。

#[inline]
pub(super) fn prefix(a: &[u8], b: &[u8]) -> usize {
    scan::<false>(a, b)
}

#[inline]
pub(super) fn suffix(a: &[u8], b: &[u8]) -> usize {
    scan::<true>(a, b)
}

#[inline]
fn scan<const REV: bool>(a: &[u8], b: &[u8]) -> usize {
    // 常见的锚点碰撞只匹配很少字节，首字节就不同不需要做 CPU 分派。
    let first_differs = if REV {
        a.last() != b.last()
    } else {
        a.first() != b.first()
    };
    if first_differs {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    if a.len().min(b.len()) >= 32 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: 只在当前 CPU/OS 支持 AVX2 时调用；长度及对齐由内核处理。
        #[allow(unsafe_code)]
        return unsafe { x86::scan_avx2::<REV>(a, b) };
    }
    scalar::<REV>(a, b)
}

#[inline]
fn scalar<const REV: bool>(a: &[u8], b: &[u8]) -> usize {
    if REV {
        a.iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(x, y)| x == y)
            .count()
    } else {
        a.iter().zip(b).take_while(|(x, y)| x == y).count()
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod x86 {
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn scan_avx2<const REV: bool>(a: &[u8], b: &[u8]) -> usize {
        let n = a.len().min(b.len());
        let (a, b) = if REV {
            (&a[a.len() - n..], &b[b.len() - n..])
        } else {
            (&a[..n], &b[..n])
        };
        let mut done = 0;
        while n - done >= 32 {
            let i = if REV { n - done - 32 } else { done };
            // SAFETY: 两个切片等长，i..i+32 都在切片内；loadu 不要求对齐。
            let (x, y) = unsafe {
                (
                    _mm256_loadu_si256(a.as_ptr().add(i).cast()),
                    _mm256_loadu_si256(b.as_ptr().add(i).cast()),
                )
            };
            let diff = !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(x, y)) as u32);
            if diff != 0 {
                return done
                    + if REV {
                        diff.leading_zeros()
                    } else {
                        diff.trailing_zeros()
                    } as usize;
            }
            done += 32;
        }
        done + if REV {
            super::scalar::<true>(&a[..n - done], &b[..n - done])
        } else {
            super::scalar::<false>(&a[done..], &b[done..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(a: &[u8], b: &[u8]) {
        assert_eq!(prefix(a, b), scalar::<false>(a, b));
        assert_eq!(suffix(a, b), scalar::<true>(a, b));
    }

    #[test]
    fn matches_scalar_at_every_difference() {
        for n in [0, 1, 7, 30, 31, 32, 33, 63, 64, 65, 95, 96, 97, 129, 257] {
            for (left, right, extra) in [(0, 0, 0), (1, 3, 7), (7, 1, 3), (15, 31, 32), (31, 17, 0)]
            {
                let a = vec![77; left + n];
                let mut b = vec![77; right + n + extra];
                let (a, b) = (&a[left..], &mut b[right..]);
                check(a, b);
                for i in 0..b.len() {
                    b[i] ^= 255;
                    check(a, b);
                    check(b, a);
                    b[i] ^= 255;
                }
            }
        }
    }
}
