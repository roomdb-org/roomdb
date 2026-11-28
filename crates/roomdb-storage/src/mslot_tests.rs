use std::collections::BTreeSet;

use crate::btree::tests::power::Map;
use crate::{Isolation, TxnId};
/// One open transaction. `touched` is every key it holds the lock on, and `wrote` is the subset
/// it changed, which its commit makes committed. `snapshot` is the committed state when it
/// began. `doomed` means a first-committer refusal, which the model predicts. `peer` means
/// another serializable transaction was open at the same time (see the module comment).
#[derive(Debug, Default)]
pub(crate) struct MSlot {
    pub(crate) id: Option<TxnId>,
    pub(crate) level: Isolation,
    pub(crate) begin_seq: u64,
    pub(crate) snapshot: Map,
    pub(crate) touched: BTreeSet<Vec<u8>>,
    pub(crate) wrote: BTreeSet<Vec<u8>>,
    pub(crate) doomed: bool,
    pub(crate) peer: bool,
}
