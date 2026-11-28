//! The mapping from user keys to stored keys.
//!
//! The key-value API stores a user key `k` as the byte [`USER_KEY_PREFIX`] followed by `k`, so
//! every stored user key starts with that byte. No SQL key does: table and index keys start with
//! a big-endian id below `0x0100_0000`, so their first byte is `0x00`, and catalog keys start with
//! `0xff`. The SQL layer writes its keys to the tree directly and never passes through this map.

use roomdb_common::{Error, Result};

/// The first byte of every stored user key.
pub(crate) const USER_KEY_PREFIX: u8 = 0x01;

/// The stored form of the user key `key`: [`USER_KEY_PREFIX`] followed by `key`.
pub(crate) fn stored_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 1);
    out.push(USER_KEY_PREFIX);
    out.extend_from_slice(key);
    out
}

/// The largest user key that fits when the tree accepts keys up to `stored_max` bytes. The prefix
/// takes one of those bytes.
pub(crate) fn max_user_key_len(stored_max: usize) -> usize {
    stored_max.saturating_sub(1)
}

/// Refuses a user key longer than `max`, the largest user key accepted.
///
/// # Errors
///
/// [`Error::KeyTooLarge`] with the user key's length and `max`.
pub(crate) fn check_user_key_len(key: &[u8], max: usize) -> Result<()> {
    if key.len() > max {
        return Err(Error::KeyTooLarge {
            len: key.len(),
            max,
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "user_key_tests.rs"]
mod tests;
