use roomdb_common::Clock;
use std::sync::{atomic::AtomicU64, atomic::Ordering};

/// A clock that only moves when the test advances it.
#[derive(Debug, Default)]
pub struct SimClock {
    pub(crate) now: AtomicU64,
}

impl SimClock {
    /// Adds `nanos` to the simulated time.
    pub fn advance(&self, nanos: u64) {
        self.now.fetch_add(nanos, Ordering::SeqCst);
    }
}

impl Clock for SimClock {
    fn now_nanos(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}
