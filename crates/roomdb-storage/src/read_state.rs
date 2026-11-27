use crate::engine::Change;
use crate::open_snapshot::OpenSnapshot;
use crate::pager::PageId;
use crate::wal::Lsn;
use std::collections::BTreeMap;

/// What a read-only engine knows about the log.
#[derive(Debug)]
pub(crate) struct ReadState {
    /// Every page change in the log, per page, in LSN order.
    pub(crate) changes: BTreeMap<PageId, Vec<Change>>,
    /// Log position up to which `changes` and the commit table are complete.
    pub(crate) scanned: Lsn,
    /// The snapshot the reads in progress use. Set by `use_snapshot` before each read, and
    /// zero when none has been chosen.
    pub(crate) snapshot: Lsn,
    /// Open snapshots, by LSN. Two snapshots taken at the same LSN share one entry.
    pub(crate) snapshots: BTreeMap<Lsn, OpenSnapshot>,
}
