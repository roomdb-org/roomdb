use roomdb_common::Rng;

/// SplitMix64: a small, fast, seedable generator. Not for cryptography.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    pub(crate) state: u64,
}

impl SplitMix64 {
    /// Creates a generator from a seed. The same seed gives the same sequence.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }
}

impl Rng for SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}
