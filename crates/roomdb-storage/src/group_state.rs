//! Progress of the log's syncs, guarded by the mutex in [`GroupCommit`](crate::group_commit::GroupCommit).

use crate::wal::Lsn;

/// What the group knows about the log. Every field is read and written under the group's mutex.
#[derive(Debug)]
pub(crate) struct GroupState {
    /// Records below this LSN are in the active log file. Set by the appender, under the tree lock,
    /// after the bytes are written. A sync that starts now makes them durable.
    pub(crate) appended: Lsn,
    /// Records below this LSN are durable.
    pub(crate) durable: Lsn,
    /// Index of the log file that holds the newest records.
    pub(crate) active: usize,
    /// A leader is running a sync outside the tree lock.
    pub(crate) syncing: bool,
    /// The first sync error, as text. Sticky: after a failed sync the log is not trusted, so
    /// nothing else is reported durable and no commit starts.
    pub(crate) failed: Option<String>,
}
