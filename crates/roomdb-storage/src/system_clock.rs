#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use roomdb_common::Clock;
use std::time::Instant;

/// Wall-clock-independent monotonic time, measured from when the clock was created.
#[derive(Debug)]
pub struct SystemClock {
    pub(crate) origin: Instant,
}

impl SystemClock {
    /// Starts a clock at zero.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_nanos(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }
}

#[cfg(test)]
#[path = "system_clock_tests.rs"]
mod tests;
