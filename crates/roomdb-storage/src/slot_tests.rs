use std::collections::BTreeSet;

use crate::TxnId;
use crate::btree::tests::power::*;
/// One writer transaction slot, as the model tracks it.
#[derive(Debug, Default)]
pub(crate) struct Slot {
    pub(crate) id: Option<TxnId>,
    /// Every key the transaction has written, which it locks.
    pub(crate) touched: BTreeSet<Vec<u8>>,
    /// The committed state when the transaction began. Its reads of other keys see this.
    pub(crate) snapshot: Map,
}
