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
const COUNTER_TAG: u8 = b'n';

/// The key of the row for the table `name`.
pub(crate) fn table_key(name: &str) -> Vec<u8> {
    tagged_key(TABLE_TAG, name)
}

/// The key of the row for the index `name`.
pub(crate) fn index_key(name: &str) -> Vec<u8> {
    tagged_key(INDEX_TAG, name)
}

/// The key of the counter that hands out table and index ids. Its value is the next id, as a
/// big-endian `u32`.
pub(crate) fn counter_key() -> Vec<u8> {
    vec![CATALOG_PREFIX, COUNTER_TAG]
}

/// The prefix shared by every table row key. The name follows it.
pub(crate) fn table_prefix() -> Vec<u8> {
    vec![CATALOG_PREFIX, TABLE_TAG]
}

/// The prefix shared by every index row key. The name follows it.
pub(crate) fn index_prefix() -> Vec<u8> {
    vec![CATALOG_PREFIX, INDEX_TAG]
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
