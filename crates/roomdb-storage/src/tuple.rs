//! Tuple header: the 25 bytes stored in front of every value in a leaf.
//!
//! `writer` is the transaction that wrote the value; `tombstone` marks a deleted
//! version; `undo` points at the previous version in the undo store (zero for none);
//! `overflow` is the first page of the chain that holds a large value (zero when the
//! value is inline, in which case the payload is the value).

use roomdb_common::Result;

use crate::pager::{corrupt, le64};
pub(crate) use crate::tuple_header::TupleHeader;

/// Bytes of header in front of each stored value.
pub(crate) const HEADER_LEN: usize = 25;

/// Builds the stored bytes for a value: header, then payload.
pub(crate) fn encode(header: TupleHeader, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&header.writer.to_le_bytes());
    out.push(u8::from(header.tombstone));
    out.extend_from_slice(&header.undo.to_le_bytes());
    out.extend_from_slice(&header.overflow.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Splits stored bytes into header and payload. Rejects malformed input.
pub(crate) fn decode(stored: &[u8]) -> Result<(TupleHeader, &[u8])> {
    if stored.len() < HEADER_LEN {
        return Err(corrupt("stored value is shorter than its tuple header"));
    }
    let tombstone = match stored[8] {
        0 => false,
        1 => true,
        flag => return Err(corrupt(format!("bad tombstone flag {flag}"))),
    };
    let header = TupleHeader {
        writer: le64(&stored[0..8]),
        tombstone,
        undo: le64(&stored[9..17]),
        overflow: le64(&stored[17..25]),
    };
    Ok((header, &stored[HEADER_LEN..]))
}

#[cfg(test)]
#[path = "tuple_tests.rs"]
mod tests;
