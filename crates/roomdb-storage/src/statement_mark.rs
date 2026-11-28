//! A statement mark: a point in one transaction's log that `BTree::rollback_to` returns to.

use crate::wal::{Lsn, TxnId};

/// A point in one transaction's log, taken before a statement runs. [`BTree::rollback_to`] undoes
/// the transaction's writes made after the mark, and keeps the writes made before it.
///
/// A mark belongs to the transaction that took it, and stays usable while that transaction is open.
/// Rolling back to a mark also undoes every write made after it, including the writes made after
/// later marks of the same transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatementMark {
    txn: TxnId,
    lsn: Lsn,
}

impl StatementMark {
    /// A mark of `txn` at log position `lsn`.
    pub(crate) fn new(txn: TxnId, lsn: Lsn) -> Self {
        Self { txn, lsn }
    }

    /// The transaction that took the mark.
    pub(crate) fn txn(&self) -> TxnId {
        self.txn
    }

    /// The log position of the mark: the transaction's last record when the mark was taken.
    pub(crate) fn lsn(&self) -> Lsn {
        self.lsn
    }
}
