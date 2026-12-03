//! The binary companion's bit kernel (ADR-0424): the number of set bits of
//! `a AND b` over two equal-length `u64` word slices, the inner step of the
//! 1-bit vector estimator. One scalar oracle that is always compiled and
//! defines the answer, and wider tiers selected at run time — hardware
//! `POPCNT` on x86-64 (it is not in the x86-64 baseline the release build is
//! pinned to, so a plain `count_ones` would compile to bit arithmetic there)
//! and NEON on aarch64 — each of which must equal the oracle on every input.
//! No tier changes the build's target CPU: a `target_feature` function
//! compiles wider code only inside itself. A wider tier (AVX2, AVX-512
//! `VPOPCNTDQ`) joins only when a measurement on hardware that has it shows
//! it pays: at the companion's row size the scan is bound by memory, not by
//! `POPCNT` throughput.

/// `popcount(a AND b)` over two slices of the same length; a length mismatch
/// is a caller bug and panics rather than counting a plausible wrong answer.
pub(crate) fn and_popcount(a: &[u64], b: &[u64]) -> u32 {
    assert_eq!(a.len(), b.len(), "and_popcount needs equal-length slices");
    and_popcount_tier(a, b)
}

/// NEON is part of the aarch64 baseline: no detection needed.
#[cfg(target_arch = "aarch64")]
fn and_popcount_tier(a: &[u64], b: &[u64]) -> u32 {
    neon::and_popcount(a, b)
}

/// Hardware `POPCNT` when the CPU reports it, else the oracle.
#[cfg(target_arch = "x86_64")]
fn and_popcount_tier(a: &[u64], b: &[u64]) -> u32 {
    if std::arch::is_x86_feature_detected!("popcnt") {
        // SAFETY: the feature was detected at run time.
        unsafe { x86::and_popcount_popcnt(a, b) }
    } else {
        and_popcount_scalar(a, b)
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn and_popcount_tier(a: &[u64], b: &[u64]) -> u32 {
    and_popcount_scalar(a, b)
}

/// The oracle: every tier is tested against it.
pub(crate) fn and_popcount_scalar(a: &[u64], b: &[u64]) -> u32 {
    a.iter().zip(b).map(|(x, y)| (x & y).count_ones()).sum()
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    /// Hardware `POPCNT` over the words.
    ///
    /// # Safety
    /// The CPU must support `popcnt`.
    #[target_feature(enable = "popcnt")]
    pub(super) unsafe fn and_popcount_popcnt(a: &[u64], b: &[u64]) -> u32 {
        a.iter().zip(b).map(|(x, y)| (x & y).count_ones()).sum()
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::*;

    /// NEON: `cnt` per byte over two words per step, widened and summed.
    pub(super) fn and_popcount(a: &[u64], b: &[u64]) -> u32 {
        let (a_blocks, a_tail) = a.as_chunks::<2>();
        let (b_blocks, b_tail) = b.as_chunks::<2>();
        let mut total = 0u32;
        for (x, y) in a_blocks.iter().zip(b_blocks) {
            // SAFETY: NEON is baseline on aarch64; the loads read two in-bounds words.
            total += unsafe {
                let v = vandq_u64(vld1q_u64(x.as_ptr()), vld1q_u64(y.as_ptr()));
                u32::from(vaddvq_u8(vcntq_u8(vreinterpretq_u8_u64(v))))
            };
        }
        total
            + a_tail
                .iter()
                .zip(b_tail)
                .map(|(x, y)| (x & y).count_ones())
                .sum::<u32>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use relate_test_support::rng::Rng;

    fn words(len: usize, rng: &mut Rng) -> Vec<u64> {
        (0..len).map(|_| rng.next_u64()).collect()
    }

    /// Every tier the host supports equals the scalar oracle on random words
    /// of every length around the block boundaries, and on all-zero and
    /// all-one words.
    #[test]
    fn every_tier_equals_the_scalar_oracle() {
        let mut rng = Rng(0x0005_eed0_fb17_c0de_u64);
        for len in (0..70).chain([127, 128, 129, 255, 256, 257, 1000]) {
            let a = words(len, &mut rng);
            let b = words(len, &mut rng);
            let want = and_popcount_scalar(&a, &b);
            assert_eq!(and_popcount(&a, &b), want, "dispatch len={len}");
            let ones = vec![u64::MAX; len];
            assert_eq!(
                and_popcount(&ones, &ones),
                64 * len as u32,
                "all ones len={len}"
            );
            let zero = vec![0u64; len];
            assert_eq!(and_popcount(&a, &zero), 0, "zero len={len}");
        }
    }

    /// A length mismatch is refused, not silently clamped.
    #[test]
    #[should_panic(expected = "equal-length")]
    fn unequal_lengths_are_refused() {
        and_popcount(&[u64::MAX; 5], &[u64::MAX; 3]);
    }
}
