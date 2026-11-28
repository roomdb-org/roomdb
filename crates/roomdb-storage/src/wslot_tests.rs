use std::collections::BTreeSet;

use crate::btree::tests::power::Map;
use crate::{Isolation, TxnId};
/// One open transaction. `touched` is every key it holds the lock on. `wrote` is the subset
/// whose current version it replaced, which its commit makes committed. `snapshot` is the
/// committed state when it began, used by a snapshot transaction for keys it has not touched.
#[derive(Debug, Default)]
pub(crate) struct WSlot {
    pub(crate) id: Option<TxnId>,
    pub(crate) level: Isolation,
    pub(crate) begin_seq: u64,
    pub(crate) snapshot: Map,
    pub(crate) touched: BTreeSet<Vec<u8>>,
    pub(crate) wrote: BTreeSet<Vec<u8>>,
    pub(crate) doomed: bool,
}
