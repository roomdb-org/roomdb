//! Shared contracts for RoomDB: the OS boundary, determinism traits and errors.
//!
//! Nothing in this crate touches the operating system. Production code lives in
//! `roomdb-storage`; deterministic test code lives in `roomdb-sim`.

#![forbid(unsafe_code)]

mod error;
mod vfs;
mod word;

pub use error::{Error, Result};
pub use vfs::{LockMode, SharedRegion, Vfs, VfsFile};
pub use word::Word;

/// Monotonic time source. Core code never reads the OS clock directly.
pub trait Clock: Send + Sync {
    /// Nanoseconds since an arbitrary fixed origin. Never goes backwards.
    fn now_nanos(&self) -> u64;
}

/// Deterministic random source. Seeded per run in tests so failures replay.
pub trait Rng {
    /// Returns the next 64 random bits.
    fn next_u64(&mut self) -> u64;
}

/// Result of one step of a background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// The task has more work and should be stepped again.
    Pending,
    /// The task has finished.
    Done,
}

/// A background worker written as a step function, so the simulator can
/// interleave it deterministically. Production drives it from a thread;
/// M1 has no background tasks yet.
pub trait Task {
    /// Performs a bounded amount of work.
    fn step(&mut self) -> Progress;
}
