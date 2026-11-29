use loom::sync::atomic::AtomicU64;
use roomdb_common::Word;
use std::sync::atomic::Ordering;

/// A `Word` over loom's atomic, so a model test can explore its interleavings.
#[derive(Debug)]
pub(crate) struct LoomWord(AtomicU64);

impl LoomWord {
    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(0))
    }
}

impl Word for LoomWord {
    fn load(&self, order: Ordering) -> u64 {
        self.0.load(order)
    }

    fn store(&self, value: u64, order: Ordering) {
        self.0.store(value, order);
    }

    fn compare_exchange(
        &self,
        current: u64,
        new: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u64, u64> {
        self.0.compare_exchange(current, new, success, failure)
    }

    fn fetch_max(&self, value: u64, order: Ordering) -> u64 {
        self.0.fetch_max(value, order)
    }
}
