//! RoomDB storage: pages, a page cache, a write-ahead log, crash recovery, a
//! B+tree and the production OS backend.
//!
//! The tree is generic over [`roomdb_common::Vfs`], so the same code runs on real
//! files ([`os::OsVfs`]) and on the deterministic simulator in `roomdb-sim`.

#![deny(unsafe_code)]

pub mod btree;
pub mod keyenc;
pub mod os;

mod coord;
mod ctl;
mod engine;
mod node;
mod pager;
mod ssi;
mod tuple;
mod wal;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tests_power;

pub use btree::{BTree, Isolation, PurgeStats};
pub use pager::{MAX_PAGE_SIZE, MIN_PAGE_SIZE, PageId};
pub use wal::TxnId;
