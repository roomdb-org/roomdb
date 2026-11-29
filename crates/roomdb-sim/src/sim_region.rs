use roomdb_common::{SharedRegion, Word};
use std::sync::{Arc, atomic::AtomicU64};

/// Shared memory on a [`SimVfs`]. Clones of the region see the same words.
#[derive(Debug)]
pub struct SimRegion {
    pub(crate) words: Arc<Vec<AtomicU64>>,
}

impl SharedRegion for SimRegion {
    fn len(&self) -> usize {
        self.words.len() * 8
    }

    fn word(&self, offset: usize) -> &dyn Word {
        assert!(
            offset.is_multiple_of(8) && offset < self.len(),
            "offset {offset} is misaligned or out of range"
        );
        &self.words[offset / 8]
    }
}
