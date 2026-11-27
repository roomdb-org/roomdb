use crate::pager::PageId;
use crate::wal::{Lsn, TxnId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TupleHeader {
    pub(crate) writer: TxnId,
    pub(crate) tombstone: bool,
    pub(crate) undo: Lsn,
    /// First page of the overflow chain that holds the value, or zero when the value is
    /// stored inline in the entry.
    pub(crate) overflow: PageId,
}

#[cfg(test)]
#[path = "tuple_header_tests.rs"]
mod tests;
