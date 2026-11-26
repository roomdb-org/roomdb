//! Tuple header: the 17 bytes stored in front of every value in a leaf.
//!
//! `writer` is the transaction that wrote the value; `tombstone` marks a deleted
//! version (unused until versions are kept); `undo` points at the previous version
//! in the undo store (zero for none, also unused until the store exists).

use roomdb_common::Result;

use crate::pager::{corrupt, le64};
use crate::wal::{Lsn, TxnId};

/// Bytes of header in front of each stored value.
pub(crate) const HEADER_LEN: usize = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TupleHeader {
    pub(crate) writer: TxnId,
    pub(crate) tombstone: bool,
    pub(crate) undo: Lsn,
}

/// Builds the stored bytes for a value: header, then payload.
pub(crate) fn encode(header: TupleHeader, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&header.writer.to_le_bytes());
    out.push(u8::from(header.tombstone));
    out.extend_from_slice(&header.undo.to_le_bytes());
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
    };
    Ok((header, &stored[HEADER_LEN..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_header_and_payload() {
        let header = TupleHeader {
            writer: 42,
            tombstone: true,
            undo: 7,
        };
        let stored = encode(header, b"payload");
        assert_eq!(stored.len(), HEADER_LEN + 7);
        let (decoded, payload) = decode(&stored).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(payload, b"payload");
    }

    #[test]
    fn rejects_short_or_malformed_input() {
        assert!(decode(&[0u8; 5]).is_err());
        let mut bad = encode(
            TupleHeader {
                writer: 1,
                tombstone: false,
                undo: 0,
            },
            b"",
        );
        bad[8] = 9;
        assert!(decode(&bad).is_err());
    }

    #[test]
    fn empty_payload_is_allowed() {
        let stored = encode(
            TupleHeader {
                writer: 3,
                tombstone: false,
                undo: 0,
            },
            b"",
        );
        let (_, payload) = decode(&stored).unwrap();
        assert!(payload.is_empty());
    }
}
