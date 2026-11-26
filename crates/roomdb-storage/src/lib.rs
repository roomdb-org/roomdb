//! RoomDB storage: pages, a page cache, a B+tree and the production OS backend.
//!
//! The tree is generic over [`roomdb_common::Vfs`], so the same code runs on real
//! files ([`os::OsVfs`]) and on the deterministic simulator in `roomdb-sim`.

#![deny(unsafe_code)]

pub mod btree;
pub mod keyenc;
pub mod os;

mod node;
mod pager;

#[cfg(test)]
mod tests;

pub use btree::BTree;
pub use pager::{MAX_PAGE_SIZE, MIN_PAGE_SIZE, PageId};
