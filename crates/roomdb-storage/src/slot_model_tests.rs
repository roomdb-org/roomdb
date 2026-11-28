use std::collections::{BTreeMap, BTreeSet};

use crate::TxnId;
/// Model state for one open transaction. `touched` is every key it has written, which it
/// locks. `snapshot` is the committed state when it began, which it reads for other keys.
#[derive(Debug, Default)]
pub(crate) struct SlotModel {
    pub(crate) id: Option<TxnId>,
    pub(crate) touched: BTreeSet<Vec<u8>>,
    pub(crate) snapshot: BTreeMap<Vec<u8>, Vec<u8>>,
}
