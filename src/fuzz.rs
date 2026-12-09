//! A small deterministic random source for random-input tests. Every decoder
//! that reads peer or file data gets hostile bytes this way, without a
//! fuzzing dependency. A failing case prints its seed and round, so it can be
//! replayed.

/// Rounds each random-input test runs. Debug builds check overflow, so these
/// also catch arithmetic that only wraps in release.
pub const ROUNDS: u64 = 3000;

/// xorshift64*: fast, deterministic, good enough to find parser panics.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn u32(&mut self) -> u32 {
        (self.u64() >> 32) as u32
    }

    /// A value in `0..n` (`n` must be above 0).
    pub fn below(&mut self, n: usize) -> usize {
        (self.u64() % n as u64) as usize
    }

    /// Integers that hit the edges more often than a uniform draw would.
    pub fn edgy_i64(&mut self) -> i64 {
        match self.below(6) {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => 0,
            3 => self.u64() as i64 % 1_000_000,
            _ => self.u64() as i64,
        }
    }

    /// Up to `max` random bytes.
    pub fn bytes(&mut self, max: usize) -> Vec<u8> {
        let n = self.below(max + 1);
        (0..n).map(|_| self.u64() as u8).collect()
    }

    /// `valid` with a few random edits: byte flips, a cut, or junk appended.
    /// Gets past the first checks of a parser more often than pure noise.
    pub fn mutate(&mut self, valid: &[u8]) -> Vec<u8> {
        let mut v = valid.to_vec();
        for _ in 0..=self.below(4) {
            match self.below(4) {
                0 if !v.is_empty() => {
                    let i = self.below(v.len());
                    v[i] = self.u64() as u8;
                }
                1 if !v.is_empty() => {
                    let i = self.below(v.len());
                    v.truncate(i);
                }
                2 => {
                    let extra = self.bytes(16);
                    v.extend(extra);
                }
                _ if !v.is_empty() => {
                    let i = self.below(v.len());
                    v[i] = [0x00, 0xff, 0x7f, 0x80][self.below(4)];
                }
                _ => {}
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rng_is_deterministic_and_spreads() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        let xs: Vec<u64> = (0..100).map(|_| a.u64()).collect();
        let ys: Vec<u64> = (0..100).map(|_| b.u64()).collect();
        assert_eq!(xs, ys);
        let mut seen = [false; 8];
        for _ in 0..200 {
            seen[a.below(8)] = true;
        }
        assert!(seen.iter().all(|s| *s));
    }
}
