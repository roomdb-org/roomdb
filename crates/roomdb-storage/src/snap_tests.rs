use crate::TxnId;
use crate::btree::tests::power::*;
/// A snapshot a process holds, with the committed state it must read.
#[derive(Debug)]
pub(crate) struct Snap {
    pub(crate) id: TxnId,
    pub(crate) state: Map,
}
