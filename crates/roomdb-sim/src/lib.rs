//! Deterministic simulation of the OS boundary.
//!
//! [`SimVfs`] is an in-memory disk. It keeps every write made since the last
//! `sync` apart from durable data, so [`SimVfs::crash`] can drop them, keep a
//! seeded random subset, or leave them as they are. Everything it does is
//! driven by explicit calls and seeds, so a failing run replays exactly.

#![forbid(unsafe_code)]

use std::io;

use crate::disk_state::DiskState;
pub use crate::sim_clock::SimClock;
pub use crate::sim_file::SimFile;
pub use crate::sim_region::SimRegion;
pub use crate::sim_vfs::SimVfs;
pub use crate::split_mix64::SplitMix64;
use roomdb_common::Rng;

/// How a crash treats writes made since the last sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashMode {
    /// Every unsynced write is lost. The disk reverts to its last-synced state.
    DropUnsynced,
    /// Each unsynced write independently survives with probability 1/2, drawn
    /// from a generator seeded with this value. Writes apply in issue order.
    KeepRandom(u64),
    /// Each unsynced write is dropped, applied in full, or applied only as a
    /// random prefix of its bytes (a torn write). Drawn from the seed.
    Torn(u64),
}

#[derive(Debug, Clone)]
pub(crate) enum Op {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
}

impl Op {
    /// The first `n` bytes of this operation, with `n` drawn from `rng`.
    /// Length changes are not torn: they apply whole or not at all.
    fn torn_prefix(&self, rng: &mut SplitMix64) -> Op {
        match self {
            Op::Write { offset, data } => {
                let n = (rng.next_u64() % (data.len() as u64 + 1)) as usize;
                Op::Write {
                    offset: *offset,
                    data: data[..n].to_vec(),
                }
            }
            Op::SetLen(len) => Op::SetLen(*len),
        }
    }
}

/// Counts one mutating operation against an armed fault. Fails once the budget is spent, and
/// the failing operation then changes nothing.
pub(crate) fn charge(disk: &mut DiskState) -> io::Result<()> {
    if let Some(left) = disk.fail_budget.as_mut() {
        if *left == 0 {
            return Err(io::Error::other(
                "injected fault: operation after the power cut",
            ));
        }
        *left -= 1;
    }
    disk.mutating_ops += 1;
    Ok(())
}

mod disk_state;
mod file_state;
mod sim_clock;
mod sim_file;
mod sim_region;
mod sim_vfs;
mod split_mix64;
