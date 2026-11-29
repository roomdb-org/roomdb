//! RoomDB: an embeddable, transactional database.
//!
//! A [`Database`] is a shared handle. Clones refer to the same database in this
//! process, and several transactions and snapshots can be open at once. Write
//! transactions lock the keys they touch; a conflicting access fails at once with
//! [`Error::Conflict`] rather than waiting. A [`Snapshot`] reads the data committed
//! when it began and never conflicts with a writer.
//!
//! # Isolation levels
//!
//! Each read-write transaction has an [`Isolation`] level, chosen with
//! [`Database::begin_with`]. [`Database::begin`] uses [`Isolation::Serializable`]. The level
//! is fixed for the transaction's life.
//!
//! - [`Isolation::Serializable`] (the default). Reads see the snapshot taken when the
//!   transaction began, and each read records a dependency on the transactions it skipped.
//!   A transaction that would close a dependency cycle fails with [`Error::Conflict`], so the
//!   histories of serializable transactions are serializable with one another.
//! - [`Isolation::Snapshot`]. Reads see the snapshot taken when the transaction began. No
//!   dependencies are tracked, so write skew is allowed. A write to a key that changed after
//!   the transaction began still fails with [`Error::Conflict`] (first committer wins), so lost
//!   updates are prevented. That failure also dooms the transaction, so it cannot commit.
//! - [`Isolation::ReadCommitted`]. Each read sees the newest committed value at that moment,
//!   plus the transaction's own writes. Non-repeatable reads and lost updates are allowed.
//!
//! At every level, a write to a key that another open transaction holds fails at once with
//! [`Error::Conflict`]. A cycle through a snapshot or read-committed transaction is not detected,
//! because those levels record no dependencies. [`Snapshot`]s from [`Database::snapshot`] and
//! [`ReadOnly`] reads are serializable.
//!
//! ```
//! use roomdb::{Database, Options, OsVfs, Vfs};
//!
//! # let dir = std::env::temp_dir().join(format!("roomdb-doc-{}", std::process::id()));
//! # std::fs::create_dir_all(&dir).unwrap();
//! # let path = dir.join("doc.roomdb").to_str().unwrap().to_owned();
//! let vfs = OsVfs;
//! let db = Database::create(&vfs, &path, Options::default()).unwrap();
//! let tx = db.begin().unwrap();
//! tx.put(b"greeting", b"hello").unwrap();
//! tx.commit().unwrap();
//! db.checkpoint().unwrap();
//! drop(db);
//!
//! let db = Database::open(&vfs, &path, Options::default()).unwrap();
//! assert_eq!(db.get(b"greeting").unwrap(), Some(b"hello".to_vec()));
//! # for suffix in ["", "-wal", "-wal-b", "-ctl", "-lock", "-shm"] {
//! #     vfs.remove(&format!("{path}{suffix}")).unwrap();
//! # }
//! ```

#![forbid(unsafe_code)]

use std::sync::{Mutex, MutexGuard};

pub use roomdb_common::{Error, Result, Vfs, VfsFile};
pub use roomdb_storage::os::{OsFile, OsVfs, SystemClock};
pub use roomdb_storage::{Isolation, PurgeStats, TxnId, VacuumStats};

pub use crate::connection::Connection;
pub use crate::database::Database;
pub use crate::options::Options;
pub use crate::output::{Output, OutputKind};
pub use crate::read_only::ReadOnly;
pub use crate::result_set::ResultSet;
pub use crate::snapshot::Snapshot;
pub use crate::sql_error::{SqlError, SqlErrorKind};
pub use crate::transaction::Transaction;
pub use crate::value::{DataType, Value};
use roomdb_storage::BTree;

pub(crate) fn lock<V: Vfs>(tree: &Mutex<BTree<V>>) -> MutexGuard<'_, BTree<V>> {
    tree.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Commits `txn` on `tree` and returns once its commit is durable and published. The tree lock is
/// held only to append the commit record and to publish it. The wait for the log sync runs without
/// the lock, so commits that arrive together share one sync (see `GroupCommit` in roomdb-storage).
/// Until the commit is published, other transactions do not see it.
///
/// A failure says which phase it came from (see [`roomdb_sql::CommitFailure`]). A failed begin
/// leaves the transaction in the state storage gives it. A failed wait ends it as aborted, because
/// the caller must not commit it again.
pub(crate) fn commit_txn<V: Vfs>(
    tree: &Mutex<BTree<V>>,
    txn: roomdb_storage::TxnId,
) -> std::result::Result<(), roomdb_sql::CommitFailure> {
    use roomdb_sql::CommitFailure;
    let (end, group) = {
        let mut tree = lock(tree);
        let end = tree.commit_begin(txn).map_err(CommitFailure::Begin)?;
        (end, tree.commit_group())
    };
    match group.wait_durable(end) {
        Ok(()) => lock(tree).commit_finish(txn).map_err(CommitFailure::Begin),
        Err(error) => {
            lock(tree).commit_abandon(txn);
            Err(CommitFailure::Sync(error))
        }
    }
}

mod connection;
mod database;
mod options;
mod output;
mod read_only;
mod result_set;
mod snapshot;
mod sql_error;
mod sql_script;
mod transaction;
mod user_key;
mod value;
