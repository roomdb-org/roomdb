//! RoomDB storage: pages, a page cache, a write-ahead log, crash recovery, a
//! B+tree and the production OS backend.
//!
//! The tree is generic over [`roomdb_common::Vfs`], so the same code runs on real
//! files ([`os::OsVfs`]) and on the deterministic simulator in `roomdb-sim`.

#![deny(unsafe_code)]

pub mod btree;
pub mod keyenc;
pub mod os;

/// Byte-level entry points for the fuzz targets. Compiled only with the `fuzzing` feature.
#[cfg(feature = "fuzzing")]
pub mod fuzz_hooks;

mod coord;
mod ctl;
mod engine;
mod group_commit;
mod group_state;
#[cfg(all(test, loom))]
mod loom_region;
#[cfg(all(test, loom))]
mod loom_word;
mod node;
mod overflow;
mod pager;
mod parent_dir;
mod ssi;
mod tuple;
mod vacuum;
mod vacuum_stats;
mod wal;

#[cfg(test)]
mod counts_tests;
mod cursor;
mod frame;
mod header;
mod limits;
#[cfg(test)]
mod mslot_tests;
mod open_snapshot;
mod os_file;
mod os_region;
mod os_vfs;
mod purge_stats;
mod range_cursor;
mod range_read;
mod read_state;
mod reader;
mod removal;
#[cfg(test)]
mod run_tests;
#[cfg(test)]
mod slot_model_tests;
#[cfg(test)]
mod slot_tests;
#[cfg(test)]
mod snap_tests;
mod span;
mod split;
mod state;
mod statement_mark;
mod system_clock;
mod tuple_header;
#[cfg(test)]
mod wslot_tests;

pub use btree::{BTree, Isolation, PurgeStats, VacuumStats};
pub use group_commit::GroupCommit;
pub use pager::{MAX_PAGE_SIZE, MIN_PAGE_SIZE, PageId};
pub use range_cursor::RangeCursor;
pub use statement_mark::StatementMark;
pub use wal::TxnId;

#[cfg(test)]
mod dep_graph;
#[cfg(test)]
mod history;
#[cfg(test)]
mod txn_record;
#[cfg(test)]
mod workload;
