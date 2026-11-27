use crate::wal::{Lsn, TxnId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TupleHeader {
    pub(crate) writer: TxnId,
    pub(crate) tombstone: bool,
    pub(crate) undo: Lsn,
}

#[cfg(test)]
#[path = "tuple_header_tests.rs"]
mod tests;
