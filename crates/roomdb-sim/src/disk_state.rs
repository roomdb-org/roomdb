use crate::file_state::FileState;
use roomdb_common::LockMode;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::AtomicU64};

#[derive(Debug, Default)]
pub(crate) struct DiskState {
    pub(crate) files: BTreeMap<String, FileState>,
    /// Locks held per file, by handle owner. Released when a handle drops or a crash happens.
    pub(crate) locks: BTreeMap<String, BTreeMap<u64, LockMode>>,
    /// Owner id for the next handle. Each open or create makes a new handle.
    pub(crate) next_owner: u64,
    /// Names created since the last `sync_dir`. A crash removes them.
    pub(crate) created_unsynced: BTreeSet<String>,
    /// Files removed since the last `sync_dir`. A crash restores them.
    pub(crate) removed_unsynced: BTreeMap<String, FileState>,
    /// Shared memory by file name. Every handle to the file maps the same words.
    pub(crate) shm: BTreeMap<String, Arc<Vec<AtomicU64>>>,
    /// The simulated monotonic clock. Moves only when a test advances it.
    pub(crate) clock_nanos: u64,
    /// Mutating operations that have succeeded. See [`SimVfs::mutating_ops`].
    pub(crate) mutating_ops: u64,
    /// Syncs that have succeeded. See [`SimVfs::syncs`].
    pub(crate) syncs: u64,
    /// Armed fault: how many more mutating operations may succeed before the next one fails.
    /// `None` when no fault is armed. See [`SimVfs::fail_after`].
    pub(crate) fail_budget: Option<u64>,
    /// Armed one-shot fault: the next file sync fails and changes nothing, then this clears.
    /// See [`SimVfs::fail_next_sync`].
    pub(crate) fail_next_sync: bool,
}
