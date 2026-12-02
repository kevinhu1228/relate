//! The one seeded PRNG the workspace's differential tests share
//! (LABS-934): deterministic, dependency-free, so a seed pins the run.

/// A seeded xorshift64*: deterministic, dependency-free.
pub struct Rng(pub u64);

impl Rng {
    /// The next word of the stream (named off `next` so it is never
    /// confused for `Iterator::next`).
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A draw from `0..n`, advancing the stream by one word. Zero policy:
    /// `below(0)` is 0 by contract (the word is still drawn), so callers
    /// never need a `max(1)` guard of their own.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    /// A draw from the unit interval `[0, 1)`, advancing the stream by one
    /// word: 53 bits of mantissa, so the step is the f64 resolution.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// A draw from `items`, advancing the stream by one word.
    ///
    /// # Panics
    ///
    /// Panics when `items` is empty — there is no choice to draw from.
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        assert!(!items.is_empty(), "Rng::pick from an empty slice");
        items[self.below(items.len() as u64) as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_stays_in_range_and_refuses_an_empty_slice() {
        let mut rng = Rng(0x5eed);
        let items = ["alpha", "beta", "gamma"];
        let draws: Vec<&str> = (0..200).map(|_| rng.pick(&items)).collect();
        assert!(draws.iter().all(|draw| items.contains(draw)));
        assert!(draws.iter().any(|&draw| draw != draws[0]));
        let empty =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rng.pick::<&str>(&[])));
        assert!(empty.is_err(), "a pick from no choice must panic");
    }
}
