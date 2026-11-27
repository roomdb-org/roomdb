//! Keys of catalog rows in the data tree, and the rule that keeps user keys out of that space.
//!
//! Every catalog key starts with [`CATALOG_PREFIX`], the byte `0xff`. The second byte is a tag:
//! `b't'` for a table row and `b'i'` for an index row. The name follows.
//!
//! No user key may start with `0xff`. The order-preserving encodings in `roomdb_storage::keyenc`
//! emit `0x00` or `0x01` as the first byte, so their keys never start with `0xff`. Raw keys written
//! straight to the tree can start with any byte, so the data layer must check them with
//! [`check_user_key`] before writing.

use crate::catalog_error::{CatalogError, CatalogResult};

/// The first byte of every catalog key. User keys must not start with it.
pub const CATALOG_PREFIX: u8 = 0xff;

const TABLE_TAG: u8 = b't';
const INDEX_TAG: u8 = b'i';

/// The key of the row for the table `name`.
pub(crate) fn table_key(name: &str) -> Vec<u8> {
    tagged_key(TABLE_TAG, name)
}

/// The key of the row for the index `name`.
pub(crate) fn index_key(name: &str) -> Vec<u8> {
    tagged_key(INDEX_TAG, name)
}

/// Refuses a user key that falls in the catalog's reserved space.
///
/// # Errors
///
/// [`CatalogError::ReservedKey`] when `key` starts with [`CATALOG_PREFIX`].
pub fn check_user_key(key: &[u8]) -> CatalogResult<()> {
    if key.first() == Some(&CATALOG_PREFIX) {
        Err(CatalogError::ReservedKey)
    } else {
        Ok(())
    }
}

fn tagged_key(tag: u8, name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(2 + name.len());
    key.push(CATALOG_PREFIX);
    key.push(tag);
    key.extend_from_slice(name.as_bytes());
    key
}

#[cfg(test)]
#[path = "catalog_key_tests.rs"]
mod tests;
