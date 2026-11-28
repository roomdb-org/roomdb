//! The B+tree: ordered key/value storage with versions, transactions, key locks
//! and logical undo.
//!
//! Each key's entry holds its newest version: a tuple header (writer, tombstone,
//! undo pointer) followed by the payload. Older versions are kept in the undo area
//! and reached through the undo pointers. A delete writes a tombstone version rather
//! than removing the entry, so the key's history stays readable.
//!
//! Concurrency: a write locks its key exclusively until commit or rollback. A write to a key
//! another transaction holds fails at once with [`Error::Conflict`], at every [`Isolation`]
//! level. Reads take no locks. A serializable or snapshot transaction reads the snapshot taken
//! when it began, and under snapshot isolation a write to a key that changed after it began also
//! fails. A read-committed transaction reads the newest committed version at each read. Only
//! serializable transactions record read-write dependencies (see the `ssi` module), which refuse
//! any serializable transaction that would close a cycle. Nothing blocks, so there is no waiting
//! and no deadlock.
//!
//! Undo is logical: a key operation is undone by restoring the stored version that
//! it replaced (or removing the key if there was none), so a rollback never restores
//! raw bytes that another transaction may share.
//!
//! Limits: keys up to `page_size / 8` bytes and values up to `MAX_VALUE_LEN` bytes. A value larger than `page_size / 4` is stored in an
//! overflow chain, not inline.
//! both stored inline. Overflow pages are not implemented.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound;

use std::io;

use roomdb_common::{Error, LockMode, Result, Vfs, VfsFile};

use std::sync::Arc;

use crate::coord::Coord;
use crate::engine::{Engine, FROZEN, Limits, View, undo_page_of};
use crate::group_commit::GroupCommit;
use crate::node::{Node, split_internal, split_leaf};
use crate::overflow;
use crate::pager::{PageId, check_page_size, corrupt};
pub use crate::purge_stats::PurgeStats;
use crate::range_cursor::{RangeCursor, below_lower};
use crate::removal::Removal;
use crate::split::Split;
use crate::ssi::{Doom, Ssi};
use crate::statement_mark::StatementMark;
use crate::tuple::{self, TupleHeader};
use crate::vacuum::Vacuum;
pub use crate::vacuum_stats::VacuumStats;
use crate::wal::{Lsn, Record, TxnId};

/// An ordered key-value store on one database, with its log and control file beside it.
pub struct BTree<V: Vfs> {
    eng: Engine<V::File>,
    /// The write lease. Holding this handle's exclusive lock makes this process the only writer.
    /// Held only to keep the lock: the lease ends when this handle closes.
    _lease: Option<V::File>,
    /// Which open transaction holds each key.
    locks: BTreeMap<Vec<u8>, TxnId>,
    /// The keys each open transaction holds, for release at its end.
    held: BTreeMap<TxnId, Vec<Vec<u8>>>,
    /// Snapshot transactions. They read without locks and cannot write.
    read_only: BTreeSet<TxnId>,
    /// When each writer transaction began, in monotonic nanoseconds, for the age limit.
    started: BTreeMap<TxnId, u64>,
    /// Writer transactions the age limit has rolled back. Their owners learn so on their next call.
    expired: BTreeSet<TxnId>,
    /// Whether a checkpoint is running, so the purge it may start does not start another.
    checkpointing: bool,
    /// Whether a purge is running. Expiring a transaction inside it ends that transaction, which
    /// reaches the automatic purge again; that nested call is skipped.
    purging: bool,
    /// Undo size below which the automatic purge at the end of a transaction is not retried. See `maybe_purge`.
    purge_gate: u64,
    /// The same gate for the purge run inside a write, which cannot reclaim the keys that write holds.
    put_purge_gate: u64,
    /// Read-write dependencies between in-process transactions, for serializability.
    ssi: RefCell<Ssi>,
    /// Isolation level of each open read-write transaction that is not serializable. A
    /// transaction missing from this map is serializable.
    levels: BTreeMap<TxnId, Isolation>,
    /// This process's attachment to the coordination file shared by all processes.
    coord: Coord<V>,
    /// Read-write transactions begun by `begin` that have not ended. While any is open, the
    /// safe LSN is zero and readers in other processes take no snapshot.
    writers: BTreeSet<TxnId>,
    /// Read-only handle: snapshots this handle held when the writer expired their shared pin,
    /// with their holder counts. Reads on them fail with `SnapshotTooOld` until they end.
    expired_snapshots: BTreeMap<TxnId, usize>,
    /// Read-only handle: when each open snapshot LSN was first pinned, in monotonic nanoseconds.
    pinned_since: BTreeMap<TxnId, u64>,
    /// Read-only handle: the snapshot LSN whose pin this process publishes, if any. It is the
    /// oldest of `pinned_since`, so the writer's horizon never passes an open snapshot.
    published: Option<TxnId>,
}

impl<V: Vfs> fmt::Debug for BTree<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BTree")
            .field("page_size", &self.page_size())
            .finish_non_exhaustive()
    }
}

/// The isolation level of a read-write transaction, chosen when it begins and fixed for its life.
///
/// Every level takes the key lock on a write, so a write to a key another open transaction
/// holds fails with [`Error::Conflict`] at every level. The levels differ in what a read sees
/// and in the checks that run against other transactions.
///
/// Serializable transactions are serializable with one another. A cycle that runs through a
/// snapshot or read-committed transaction is not detected, because those transactions record no
/// dependencies. Read-only snapshots taken with [`BTree::begin_snapshot`] are always serializable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Isolation {
    /// Serializable snapshot isolation, and the level [`BTree::begin`] uses. Reads see the
    /// snapshot taken when the transaction began, and each read records a read-write dependency.
    /// A transaction that becomes a pivot (it has an incoming and an outgoing dependency) is
    /// refused, so a pivot cannot commit. A write to a key that changed after the transaction
    /// began also fails.
    #[default]
    Serializable,
    /// Snapshot isolation. Reads see the snapshot taken when the transaction began. No
    /// dependencies are recorded and no pivot is refused, so write skew is allowed. A write still
    /// fails with [`Error::Conflict`] if the key changed after the transaction began (first
    /// committer wins), so lost updates are prevented. That failure dooms the transaction: it
    /// cannot commit, and its later calls fail with a `Conflict` that names the key change.
    Snapshot,
    /// Read committed. Each read sees the newest committed version of the key at the moment of
    /// the read, plus the transaction's own writes. There is no snapshot, no dependency tracking
    /// and no first-committer check, so non-repeatable reads and lost updates are allowed.
    ReadCommitted,
}

/// Where a version is stored: in its leaf entry, or in the undo area.
#[derive(Debug, Clone, Copy)]
enum Loc {
    Entry,
    Undo(u64),
}

/// The data file's name is `path`. Its two log files are `path-wal` and `path-wal-b`
/// (the log is copied into whichever is inactive at each truncation), and its control and
/// lock files are `path-ctl` and `path-lock`.
fn companion_names(path: &str) -> [String; 5] {
    [
        path.to_owned(),
        format!("{path}-wal"),
        format!("{path}-wal-b"),
        format!("{path}-ctl"),
        format!("{path}-lock"),
    ]
}

/// Test-only hook points in [`BTree::read_snapshot`], one on each side of the read.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadPoint {
    /// After the pin check that precedes the read, before the read.
    BeforeRead,
    /// After the read, before the pin check that follows it.
    AfterRead,
    /// After the checks that precede a key-range step, before its search reads any page.
    BeforeSeek,
}

/// A hook armed for one read point, to run once.
#[cfg(test)]
type ReadHook = (ReadPoint, Box<dyn FnOnce()>);

#[cfg(test)]
thread_local! {
    /// The hook armed on this thread. Thread-local, so each test has its own.
    static READ_HOOK: std::cell::RefCell<Option<ReadHook>> = const { std::cell::RefCell::new(None) };
}

/// Arms `hook` to run once, at `point`, during the next snapshot read on this thread.
#[cfg(test)]
pub(crate) fn set_read_hook(point: ReadPoint, hook: Box<dyn FnOnce()>) {
    READ_HOOK.with(|slot| *slot.borrow_mut() = Some((point, hook)));
}

/// Runs the armed hook if it is for `point`. The cell is released before the hook runs, so the
/// hook may arm or use other hooks.
#[cfg(test)]
fn run_read_hook(point: ReadPoint) {
    let hook = READ_HOOK.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|(p, _)| *p == point) {
            slot.take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

/// The error for a transaction that serializability ruled out.
fn serialization_failure(txn: TxnId) -> Error {
    Error::Conflict(format!(
        "serialization failure: transaction {txn} would close a dependency cycle"
    ))
}

/// The error for a transaction that an earlier refusal doomed, named by the reason it was doomed.
fn doom_failure(txn: TxnId, reason: Doom) -> Error {
    match reason {
        Doom::FirstCommitter => Error::Conflict(format!(
            "transaction {txn}: a key it wrote changed after it began, so it cannot continue; roll it back"
        )),
        Doom::Pivot => serialization_failure(txn),
    }
}

/// Where the value of a visible version is: copied out of the stored tuple when it is inline, or
/// in the overflow chain that starts at the given page.
enum Located {
    Inline(Vec<u8>),
    Chain(PageId),
}

/// Passes the value at `located` to `visit`: one chunk for an inline value, and one chunk per page
/// for an overflow value. `checked` validates the whole chain before the first chunk is passed on.
/// Returns whether there is a value.
fn deliver<F: VfsFile>(
    eng: &Engine<F>,
    view: View,
    located: Option<Located>,
    checked: bool,
    visit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<bool> {
    match located {
        None => Ok(false),
        Some(Located::Inline(payload)) => {
            visit(&payload)?;
            Ok(true)
        }
        Some(Located::Chain(first)) => {
            if checked {
                overflow::visit_checked_chain(eng, view, first, visit)?;
            } else {
                overflow::visit_chain(eng, view, first, visit)?;
            }
            Ok(true)
        }
    }
}

/// Commit-status entries above which a checkpoint purges first, so the checkpoint record
/// stays small.
const COMMIT_TABLE_LIMIT: usize = 4096;

/// Largest value [`BTree::put`] accepts, in bytes.
pub const MAX_VALUE_LEN: usize = 1 << 24;

/// How long a reader may hold a snapshot before the writer expires it, unless the
/// database was created with another limit: ten minutes, in nanoseconds.
pub const DEFAULT_MAX_TRANSACTION_AGE_NANOS: u64 = 10 * 60 * 1_000_000_000;

/// Undo size in bytes above which an alert is raised, unless the database was created with
/// another limit: 1 GiB.
pub const DEFAULT_UNDO_ALERT_BYTES: u64 = 1 << 30;

/// Undo size in bytes above which the writer purges on its own, unless the database was created
/// with another limit: 512 MiB, half the alert. Purge scans the whole tree, so it runs well before
/// the alert, and the alert fires only when purge cannot keep up, such as while a reader holds old versions.
pub const DEFAULT_UNDO_PURGE_BYTES: u64 = 1 << 29;

impl<V: Vfs> BTree<V> {
    /// Creates a new database with the default transaction age limit. Fails if any of its
    /// files already exists.
    pub fn create(vfs: &V, path: &str, page_size: u32, cache_pages: usize) -> Result<Self> {
        Self::create_with_max_transaction_age(
            vfs,
            path,
            page_size,
            cache_pages,
            DEFAULT_MAX_TRANSACTION_AGE_NANOS,
        )
    }

    /// Creates a new database. `max_transaction_age_nanos` is how long a reader in another
    /// process may keep a snapshot before the writer expires it. It is stored in the
    /// file, so every process agrees on it. Fails if any of the files already exists.
    pub fn create_with_max_transaction_age(
        vfs: &V,
        path: &str,
        page_size: u32,
        cache_pages: usize,
        max_transaction_age_nanos: u64,
    ) -> Result<Self> {
        Self::create_with_undo_limits(
            vfs,
            path,
            page_size,
            cache_pages,
            max_transaction_age_nanos,
            DEFAULT_UNDO_ALERT_BYTES,
            DEFAULT_UNDO_PURGE_BYTES,
        )
    }

    /// Creates a new database with its undo alert and automatic purge thresholds, in bytes.
    /// Both are stored in the file, so every process agrees on them. Fails if either is zero,
    /// or if any of the files already exists.
    pub fn create_with_undo_limits(
        vfs: &V,
        path: &str,
        page_size: u32,
        cache_pages: usize,
        max_transaction_age_nanos: u64,
        undo_alert_bytes: u64,
        undo_purge_bytes: u64,
    ) -> Result<Self> {
        let size = check_page_size(page_size)?;
        if max_transaction_age_nanos == 0 {
            return Err(Error::BadTransactionAge);
        }
        if undo_alert_bytes == 0 || undo_purge_bytes == 0 {
            return Err(Error::BadUndoThreshold);
        }
        let limits = Limits {
            max_transaction_age: max_transaction_age_nanos,
            undo_alert_bytes,
            undo_purge_bytes,
        };
        let [data, wal, wal_b, ctl, lock] = companion_names(path);
        let mut lease = vfs.create(&lock)?;
        lease.lock(LockMode::Exclusive).map_err(lock_error)?;
        let data = vfs.create(&data)?;
        let wal_a = vfs.create(&wal)?;
        let wal_b_file = vfs.create(&wal_b)?;
        let ctl = vfs.create(&ctl)?;
        let coord = Coord::attach(vfs, path, max_transaction_age_nanos)?;
        coord.clear_data_written();
        vfs.sync_dir(parent_dir(path))?;
        let syncs = [vfs.open(&wal)?, vfs.open(&wal_b)?];
        let eng = Engine::create(
            data,
            [wal_a, wal_b_file],
            syncs,
            ctl,
            size,
            cache_pages,
            limits,
        )?;
        // No transaction is open yet, so the safe LSN is the stable LSN.
        let at = eng.log_end();
        coord.set_stable(at);
        coord.set_safe(at);
        Ok(Self::with_parts(eng, Some(lease), coord))
    }

    /// The handle's state around an engine and a coordination attachment, with nothing open.
    fn with_parts(eng: Engine<V::File>, lease: Option<V::File>, coord: Coord<V>) -> Self {
        Self {
            eng,
            _lease: lease,
            locks: BTreeMap::new(),
            held: BTreeMap::new(),
            read_only: BTreeSet::new(),
            started: BTreeMap::new(),
            expired: BTreeSet::new(),
            checkpointing: false,
            purging: false,
            purge_gate: 0,
            put_purge_gate: 0,
            ssi: RefCell::new(Ssi::default()),
            levels: BTreeMap::new(),
            coord,
            writers: BTreeSet::new(),
            expired_snapshots: BTreeMap::new(),
            pinned_since: BTreeMap::new(),
            published: None,
        }
    }

    /// Opens a database. If the last run ended with transactions still open, they
    /// are rolled back and a checkpoint is written before this returns.
    pub fn open(vfs: &V, path: &str, cache_pages: usize) -> Result<Self> {
        let [data, wal, wal_b, ctl, lock] = companion_names(path);
        // Take the lease before touching the data: recovery must never run beside another writer.
        let mut lease = vfs.open(&lock)?;
        lease.lock(LockMode::Exclusive).map_err(lock_error)?;
        let data = vfs.open(&data)?;
        let syncs = [vfs.open(&wal)?, vfs.open(&wal_b)?];
        let wal_a = vfs.open(&wal)?;
        let wal_b = vfs.open(&wal_b)?;
        let ctl = vfs.open(&ctl)?;
        let eng = Engine::open(data, [wal_a, wal_b], syncs, ctl, cache_pages)?;
        let coord = Coord::attach(vfs, path, eng.max_transaction_age())?;
        let mut tree = Self::with_parts(eng, Some(lease), coord);
        let mut losers = tree.eng.open_txns();
        losers.sort_by_key(|&(_, last)| std::cmp::Reverse(last));
        for (txn, _) in losers {
            tree.rollback(txn)?;
        }
        tree.checkpoint()?;
        Ok(tree)
    }

    /// Opens a database read-only, beside a writer that may be running. Nothing is
    /// recovered or written. Reads go through snapshots: [`BTree::begin_snapshot`]
    /// takes one at the latest committed point, and [`BTree::get`] reads it.
    pub fn open_read_only(vfs: &V, path: &str, cache_pages: usize) -> Result<Self> {
        let [data, wal, wal_b, ctl, _lock] = companion_names(path);
        let data = vfs.open(&data)?;
        let syncs = [vfs.open(&wal)?, vfs.open(&wal_b)?];
        let wal_a = vfs.open(&wal)?;
        let wal_b = vfs.open(&wal_b)?;
        let ctl = vfs.open(&ctl)?;
        let coord = Coord::attach_reader(vfs, path)?;
        let eng = Engine::open_reader(data, [wal_a, wal_b], syncs, ctl, cache_pages)?;
        Ok(Self::with_parts(eng, None, coord))
    }

    /// How long a reader may hold a snapshot before it is expired, in nanoseconds.
    pub fn max_transaction_age_nanos(&self) -> u64 {
        self.eng.max_transaction_age()
    }

    /// Whether this handle was opened read-only.
    pub fn is_read_only(&self) -> bool {
        self.eng.is_reader()
    }

    /// Fails on a read-only handle. Every change to the database goes through here.
    fn writable(&self) -> Result<()> {
        if self.is_read_only() {
            Err(Error::ReadOnlyDatabase)
        } else {
            Ok(())
        }
    }

    /// Starts a serializable transaction and returns its id. Same as
    /// [`BTree::begin_with`] with [`Isolation::Serializable`].
    pub fn begin(&mut self) -> Result<TxnId> {
        self.begin_with(Isolation::Serializable)
    }

    /// Starts a read-write transaction at `level` and returns its id. The level is fixed for the
    /// transaction's life. See [`Isolation`] for what each level guarantees.
    pub fn begin_with(&mut self, level: Isolation) -> Result<TxnId> {
        self.writable()?;
        self.expire_transactions()?;
        // No snapshot may be taken in other processes while this transaction is open.
        self.coord.set_safe(0);
        let txn = self.eng.begin()?;
        self.writers.insert(txn);
        self.started.insert(txn, self.coord.now());
        self.ssi.get_mut().begin(txn);
        if level != Isolation::Serializable {
            self.levels.insert(txn, level);
        }
        Ok(txn)
    }

    /// The isolation level of an open transaction. Snapshot transactions from
    /// [`BTree::begin_snapshot`] are serializable.
    fn isolation_of(&self, txn: TxnId) -> Isolation {
        self.levels
            .get(&txn)
            .copied()
            .unwrap_or(Isolation::Serializable)
    }

    /// Number of commit-status entries held. Checkpoints purge once it passes a limit.
    pub(crate) fn commit_table_len(&self) -> usize {
        self.eng.commit_table_len()
    }

    /// Tests make the next checkpoint fail after it copies the log.
    #[cfg(test)]
    pub(crate) fn fail_next_checkpoint_after_copy(&mut self) {
        Engine::<V::File>::fail_next_checkpoint_after_copy();
    }

    /// Transactions the dependency tracker still holds. Tests check that it is pruned.
    #[cfg(test)]
    pub(crate) fn ssi_tracked(&self) -> usize {
        self.ssi.borrow().tracked_len()
    }

    /// Log position the next record takes. Tests compare it with the bytes copied.
    #[cfg(test)]
    pub(crate) fn log_end(&self) -> u64 {
        self.eng.log_end()
    }

    /// The purge horizon this process computes now. Tests check what a pinned reader holds it to.
    #[cfg(test)]
    pub(crate) fn purge_horizon(&mut self) -> Result<u64> {
        self.coord.purge_horizon()
    }

    /// Starts a read-only snapshot transaction. Its reads see exactly the data
    /// committed before it began. They take no locks and record no serializable
    /// dependencies, so they never wait for or conflict with writers, and they cannot be
    /// refused at commit. The snapshot still expires when it outlives the age limit.
    ///
    /// On a read-only handle the snapshot is taken at the safe LSN, which exists only while no
    /// read-write transaction is open in any process. Otherwise this fails with
    /// [`Error::Conflict`], and the caller retries. Several snapshots may be open at once.
    pub fn begin_snapshot(&mut self) -> Result<TxnId> {
        if self.is_read_only() {
            return self.begin_reader_snapshot();
        }
        self.expire_transactions()?;
        let txn = self.eng.begin()?;
        self.started.insert(txn, self.coord.now());
        self.ssi.get_mut().begin(txn);
        self.read_only.insert(txn);
        self.publish_snapshots();
        Ok(txn)
    }

    /// Commits a transaction. Returns once its changes are durable and published. On a read-only
    /// handle, ends a snapshot instead. If the wait fails, the transaction ends as aborted and the
    /// error is returned.
    ///
    /// This waits for the log sync with the handle held. Commits from other threads cannot append
    /// while it waits, so they cannot join its sync. A caller that holds a lock on the handle
    /// should use [`BTree::commit_begin`], [`BTree::commit_group`], and then either
    /// [`BTree::commit_finish`] or [`BTree::commit_abandon`], which release the lock during the
    /// wait.
    pub fn commit(&mut self, txn: TxnId) -> Result<()> {
        if self.is_read_only() {
            return self.end_reader_snapshot(txn, true);
        }
        let end = self.commit_begin(txn)?;
        match self.eng.commit_group().wait_durable(end) {
            Ok(()) => self.commit_finish(txn),
            Err(error) => {
                self.commit_abandon(txn);
                Err(error)
            }
        }
    }

    /// First half of a commit. Checks that the transaction may commit, and appends its `Commit`
    /// record. The transaction stays open for visibility and conflicts, so other transactions see
    /// its changes as uncommitted and its keys stay locked. Returns the log position just past that
    /// record. The commit is durable once the group reports that position durable.
    ///
    /// Then the caller waits for that position on [`BTree::commit_group`], without this handle's
    /// lock. If the wait returns `Ok`, the caller calls [`BTree::commit_finish`], which publishes
    /// the commit. If the wait fails, the caller calls [`BTree::commit_abandon`]. Concurrent
    /// commits that wait together share one log sync.
    pub fn commit_begin(&mut self, txn: TxnId) -> Result<Lsn> {
        self.writable()?;
        self.eng.check_log()?;
        self.expire_transactions()?;
        if self.expired.remove(&txn) {
            return Err(Error::TransactionTooOld);
        }
        // A doomed transaction cannot commit at any level. A pivot cannot commit either, but
        // only a serializable transaction can be a pivot: non-serializable ones never gain an
        // outgoing dependency (see `ssi`).
        let serializable = self.isolation_of(txn) == Isolation::Serializable;
        if let Some(reason) = self.ssi.get_mut().doom_reason(txn) {
            self.started.remove(&txn);
            self.rollback_writer(txn)?;
            return Err(doom_failure(txn, reason));
        }
        if serializable && self.ssi.get_mut().is_pivot(txn) {
            self.started.remove(&txn);
            self.rollback_writer(txn)?;
            return Err(serialization_failure(txn));
        }
        // Expiry skips the transaction from here on: rolling it back would append records after
        // its `Commit` record.
        self.started.remove(&txn);
        let end = self.eng.commit_append(txn)?;
        self.ssi.get_mut().mark_committing(txn);
        Ok(end)
    }

    /// The group that shares this handle's log syncs. See [`BTree::commit_begin`].
    pub fn commit_group(&self) -> Arc<GroupCommit<V::File>> {
        self.eng.commit_group()
    }

    /// Ends a commit whose wait failed. The transaction counts as aborted in this process: it is
    /// never published, and its keys and writer state are released. Nothing is logged for it,
    /// because its `Commit` record may be in the log and any record after it would be read as a
    /// commit. After a failed sync the database refuses commits and log syncs, so the record
    /// cannot be made durable by this process later. What a crash leaves depends on whether the
    /// record reached the disk. If it did, recovery commits the transaction. If it did not,
    /// recovery undoes it. That is the one case where the caller's error and the disk can disagree.
    pub fn commit_abandon(&mut self, txn: TxnId) {
        self.eng.abandon_commit(txn);
        self.writers.remove(&txn);
        self.levels.remove(&txn);
        self.read_only.remove(&txn);
        self.ssi.get_mut().forget(txn);
        self.release(txn);
    }

    /// Second half of a commit, after the wait for its record returned `Ok`. Publishes the commit
    /// to readers that begin from now on, releases the transaction's keys and its writer state,
    /// publishes the stable LSN without syncing, drops clean cache pages, and runs the maintenance
    /// that waits for an operation boundary: snapshot publication, purge and checkpoint.
    pub fn commit_finish(&mut self, txn: TxnId) -> Result<()> {
        self.eng.finish_commit(txn)?;
        self.writers.remove(&txn);
        self.levels.remove(&txn);
        self.read_only.remove(&txn);
        // The commit is published at the current end, so readers that began earlier stay
        // concurrent with it. See `Engine::finish_commit`.
        self.ssi.get_mut().committed(txn, self.eng.log_end());
        self.release(txn);
        self.publish_stable_lazy();
        self.eng.trim_pages()?;
        self.publish_snapshots();
        self.maybe_purge(true)?;
        self.maybe_checkpoint()
    }

    /// Undoes a transaction's changes and ends it. On a read-only handle, ends a snapshot.
    pub fn rollback(&mut self, txn: TxnId) -> Result<()> {
        if self.is_read_only() {
            return self.end_reader_snapshot(txn, false);
        }
        self.expire_transactions()?;
        if self.expired.remove(&txn) {
            return Ok(());
        }
        self.started.remove(&txn);
        self.rollback_writer(txn)
    }

    /// Undoes and ends a writer transaction. Used by rollback and by the age limit.
    fn rollback_writer(&mut self, txn: TxnId) -> Result<()> {
        let last = self.eng.last_of(txn)?;
        self.undo_chain(txn, last, 0)?;
        self.eng.abort(txn)?;
        self.writers.remove(&txn);
        self.levels.remove(&txn);
        self.eng.reload_header()?;
        self.ssi.get_mut().forget(txn);
        self.read_only.remove(&txn);
        self.release(txn);
        self.end_operation()
    }

    /// Ends writer transactions older than the transaction age limit. Each is rolled
    /// back, so it stops holding keys and its changes are undone. Its owner learns of it
    /// on its next call.
    fn expire_transactions(&mut self) -> Result<()> {
        if self.started.is_empty() {
            return Ok(());
        }
        let now = self.coord.now();
        let limit = self.eng.max_transaction_age();
        let stale: Vec<TxnId> = self
            .started
            .iter()
            .filter(|(_, begun)| now.saturating_sub(**begun) > limit)
            .map(|(&txn, _)| txn)
            .collect();
        for txn in stale {
            self.started.remove(&txn);
            self.rollback_writer(txn)?;
            self.expired.insert(txn);
        }
        Ok(())
    }

    /// Fails with `TransactionTooOld` if the age limit ended `txn`.
    fn check_alive(&mut self, txn: TxnId) -> Result<()> {
        self.expire_transactions()?;
        if self.expired.contains(&txn) {
            Err(Error::TransactionTooOld)
        } else {
            Ok(())
        }
    }

    /// Fails with `TransactionTooOld` if `txn` has expired, or is past the age limit. It ends no
    /// other transaction: that happens on the next `&mut` call, as `check_alive` does.
    fn check_alive_now(&self, txn: TxnId) -> Result<()> {
        let stale = self.started.get(&txn).is_some_and(|&begun| {
            self.coord.now().saturating_sub(begun) > self.eng.max_transaction_age()
        });
        if stale || self.expired.contains(&txn) {
            Err(Error::TransactionTooOld)
        } else {
            Ok(())
        }
    }

    /// The view a read of `txn` uses: the snapshot that `txn` names on a read-only handle, and the
    /// writer's current pages otherwise.
    fn view_of(&self, txn: TxnId) -> View {
        if self.is_read_only() {
            View::Snapshot(txn)
        } else {
            View::Current
        }
    }

    /// Ends the snapshots of a read-only handle whose shared pin the writer expired. Reads report
    /// an expiry without recording it, so the handle's bookkeeping is brought up to date here,
    /// before the next call that changes the handle's snapshots.
    fn sync_pin(&mut self) {
        if self
            .published
            .is_some_and(|held| !self.coord.pin_valid(held))
        {
            self.expire_pins();
        }
    }

    /// Takes a snapshot on a read-only handle at the safe LSN. The first snapshot pins it. Later
    /// ones share the pin, which stays at the oldest snapshot held.
    fn begin_reader_snapshot(&mut self) -> Result<TxnId> {
        let now = self.coord.now();
        match self.published {
            Some(held) if !self.coord.pin_valid(held) => self.expire_pins(),
            _ => {}
        }
        let fresh = self.published.is_none();
        let at = self.coord.pin_safe(self.published, now)?;
        if fresh {
            self.published = Some(at);
        }
        match self.hold_at(at, now) {
            Ok(txn) => Ok(txn),
            Err(e) => {
                // Withdraws a fresh pin that nothing holds, and any pin left over from `hold_at`.
                self.publish_pin();
                Err(e)
            }
        }
    }

    /// Adds a holder to the snapshot at `at` and publishes the pin for the oldest snapshot.
    fn hold_at(&mut self, at: TxnId, now: u64) -> Result<TxnId> {
        if self.expired_snapshots.contains_key(&at) {
            // The old holders of this LSN are still open. A new holder would share their id.
            return Err(Error::SnapshotTooOld);
        }
        self.pinned_since.entry(at).or_insert(now);
        if !self.publish_pin() {
            return Err(Error::SnapshotTooOld);
        }
        match self.eng.begin_snapshot(at) {
            Ok(txn) => {
                self.read_only.insert(txn);
                Ok(txn)
            }
            Err(e) => {
                // Reloading the header after an expiry can read a page the snapshot cannot see,
                // which the engine reports as corruption. The pin shows that it is an expiry, so
                // report it as one, as the read path does.
                let expired = self
                    .published
                    .is_some_and(|held| !self.coord.pin_valid(held));
                if !self.read_only.contains(&at) {
                    self.pinned_since.remove(&at);
                }
                self.publish_pin();
                if expired && matches!(e, Error::Corrupt(_)) {
                    self.expire_pins();
                    return Err(Error::SnapshotTooOld);
                }
                Err(e)
            }
        }
    }

    /// Makes the words this process publishes match its oldest open snapshot. Raising the pin
    /// is the only change ever made to it, and it is made by compare-and-swap. Returns false
    /// when the writer expired the pin: every snapshot then ends in `expire_pins`.
    fn publish_pin(&mut self) -> bool {
        let target = self
            .pinned_since
            .first_key_value()
            .map(|(&lsn, &since)| (lsn, since));
        match (self.published, target) {
            (Some(published), Some((lsn, since))) if published != lsn => {
                if self.coord.move_pin(published, lsn, since) {
                    self.published = Some(lsn);
                    true
                } else {
                    self.expire_pins();
                    false
                }
            }
            (Some(_), None) => {
                self.published = None;
                self.coord.clear_snapshot();
                true
            }
            _ => true,
        }
    }

    /// Ends every snapshot this handle holds, because the writer expired the shared pin. Their
    /// holders learn so on their next call, and end them as usual.
    fn expire_pins(&mut self) {
        for (at, holders) in self.eng.drop_snapshots() {
            if self.read_only.contains(&at) {
                self.expired_snapshots.insert(at, holders);
            }
        }
        self.read_only.clear();
        self.pinned_since.clear();
        self.published = None;
        self.coord.clear_snapshot();
    }

    /// Ends one holder of a snapshot on a read-only handle. Committing an expired snapshot
    /// reports that it expired. Rolling it back is quiet.
    fn end_reader_snapshot(&mut self, txn: TxnId, commit: bool) -> Result<()> {
        self.sync_pin();
        if let Some(holders) = self.expired_snapshots.get_mut(&txn) {
            *holders -= 1;
            if *holders == 0 {
                self.expired_snapshots.remove(&txn);
            }
            return if commit {
                Err(Error::SnapshotTooOld)
            } else {
                Ok(())
            };
        }
        if !self.read_only.contains(&txn) {
            return Err(Error::NoTransaction);
        }
        if self.eng.end_snapshot(txn) {
            self.read_only.remove(&txn);
            self.pinned_since.remove(&txn);
        }
        self.publish_pin();
        Ok(())
    }

    /// Publishes the stable LSN and the safe LSN, and returns the stable LSN. The log is made
    /// durable first, so a process that starts after a power loss never reads past the durable
    /// log at an LSN published here. The safe LSN is the stable LSN only when no read-write
    /// transaction is open, and zero otherwise. The stable LSN is stored first, but no reader in
    /// another process reads it, so that order is not relied on across processes.
    /// Publishes the stable and safe LSNs without syncing. Stable is the durable LSN, so it never
    /// passes the durable log. Safe is that LSN only when no writer is open and every record is
    /// durable. Used on the commit path, where the group's sync makes the record durable.
    fn publish_stable_lazy(&mut self) {
        let at = self.eng.durable();
        self.coord.set_stable(at);
        let quiet = self.writers.is_empty() && at == self.eng.log_end();
        self.coord.set_safe(if quiet { at } else { 0 });
    }

    fn publish_stable(&mut self) -> Result<Lsn> {
        self.eng.sync_log()?;
        let at = self.eng.log_end();
        self.coord.set_stable(at);
        self.coord
            .set_safe(if self.writers.is_empty() { at } else { 0 });
        Ok(at)
    }

    /// Called when a transaction ends: the log is at an operation boundary, so readers
    /// may take their snapshot here, and the oldest live snapshot is republished.
    fn end_operation(&mut self) -> Result<()> {
        self.publish_stable()?;
        self.publish_snapshots();
        self.maybe_purge(true)?;
        self.maybe_checkpoint()
    }

    /// Checkpoints once the dirty pages have outgrown the cache. Called only at
    /// operation boundaries, so the data file never holds half an operation.
    fn maybe_checkpoint(&mut self) -> Result<()> {
        if self.eng.checkpoint_due() {
            self.checkpoint()
        } else {
            Ok(())
        }
    }

    /// Purges once undo passes the purge threshold. Called at operation boundaries, like
    /// [`BTree::maybe_checkpoint`]. `at_end` is true when a transaction has just ended and
    /// released its keys, the only time that transaction's own old versions can be reclaimed.
    ///
    /// A purge that cannot get undo below the threshold (a reader holds old versions back) is
    /// not retried until undo has grown by another threshold. Otherwise a long reader would make
    /// every write scan the whole tree. The gate resets once undo is back under the threshold.
    fn maybe_purge(&mut self, at_end: bool) -> Result<()> {
        if self.purging {
            return Ok(());
        }
        let limit = self.eng.header().undo_purge_bytes;
        let bytes = self.undo_bytes()?;
        if bytes <= limit {
            self.purge_gate = 0;
            self.put_purge_gate = 0;
            return Ok(());
        }
        let gate = if at_end {
            self.purge_gate
        } else {
            self.put_purge_gate
        };
        if bytes <= gate {
            return Ok(());
        }
        self.purge()?;
        let after = self.undo_bytes()?;
        let next = if after > limit {
            after.saturating_add(limit)
        } else {
            0
        };
        if at_end {
            self.purge_gate = next;
        } else {
            self.put_purge_gate = next;
        }
        Ok(())
    }

    /// Bytes held by undo pages: superseded versions kept for readers and for rollback. Read
    /// from the header, so it costs no I/O beyond the header page. Purge frees pages it no
    /// longer needs, except the tail page, and freed pages are not returned to the OS.
    ///
    /// On a read-only handle the header is the one of the newest open snapshot. With no snapshot
    /// open, a snapshot is taken for the purpose and ended at once, so this fails with
    /// [`Error::Conflict`] while a write transaction is open, as [`BTree::begin_snapshot`] does.
    pub fn undo_bytes(&mut self) -> Result<u64> {
        let page = self.page_size() as u64;
        let pages = if self.is_read_only() {
            self.reader_undo_pages()?
        } else {
            self.eng.header().undo_pages
        };
        Ok(pages.saturating_mul(page))
    }

    /// Undo pages as a read-only handle sees them. See [`BTree::undo_bytes`].
    fn reader_undo_pages(&mut self) -> Result<u64> {
        if let Some(header) = self.eng.newest_snapshot_header() {
            return Ok(header.undo_pages);
        }
        let txn = self.begin_reader_snapshot()?;
        let pages = self.eng.header_at(View::Snapshot(txn))?.undo_pages;
        self.end_reader_snapshot(txn, false)?;
        Ok(pages)
    }

    /// Whether undo is above the alert threshold stored in the file. Nothing is blocked or
    /// logged when it is: the caller decides what to do. Read-only handles have no alert.
    pub fn undo_over_alert(&mut self) -> Result<bool> {
        Ok(self.undo_bytes()? > self.eng.header().undo_alert_bytes)
    }

    /// Publishes this process's oldest live snapshot to the coordination file, or
    /// clears its slot when none is open.
    fn publish_snapshots(&self) {
        match self.ssi.borrow().oldest_active() {
            Some(oldest) => self.coord.publish_snapshot(oldest),
            None => self.coord.clear_snapshot(),
        }
    }

    /// Writes a checkpoint, which bounds how much log recovery must replay.
    ///
    /// The data file is overwritten only if every reader in another process is at or
    /// past this point. A reader older than it still reads the old pages, so while one
    /// is open the checkpoint writes nothing and returns `Ok`. The next call tries again.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.writable()?;
        // Purge ends with a commit, which may ask for a checkpoint. That one is skipped:
        // this one is already running.
        if self.checkpointing {
            return Ok(());
        }
        self.checkpointing = true;
        let result = self.checkpoint_now();
        self.checkpointing = false;
        result
    }

    fn checkpoint_now(&mut self) -> Result<()> {
        // Every checkpoint record carries the commit table. Purge freezes the versions of
        // old commits, which lets the table forget them, so run it once the table is large.
        if self.commit_table_len() > COMMIT_TABLE_LIMIT {
            self.purge()?;
        }
        self.checkpoint_gated()
    }

    /// Writes a checkpoint if every reader in another process is at or past the log end, and
    /// otherwise writes nothing and returns `Ok`.
    fn checkpoint_gated(&mut self) -> Result<()> {
        // Between operations, so the log end is a consistent point for readers. Published
        // before the horizon check, so a held-back checkpoint still publishes the safe LSN.
        let at = self.publish_stable()?;
        if self.coord.read_horizon()? < at {
            return Ok(());
        }
        // The data file may receive pages up to `at` from here on. Readers that pin below it
        // are refused from now until the safe LSN moves past it. The flush writes only pages
        // below `at`, because it runs before the checkpoint record is appended.
        self.coord.note_data_written(at);
        self.eng.checkpoint()
    }

    /// Moves the in-use pages at the end of the file into free holes below them, rewrites every
    /// reference to a moved page, and cuts the file to the pages in use. See `vacuum.rs`.
    ///
    /// Refused with [`Error::Conflict`] while any transaction is open in this process, or while a
    /// reader in another process holds a snapshot older than the log end. Nothing is moved then.
    /// The moves commit as one transaction. The file is cut by a checkpoint after that commit, and
    /// that checkpoint waits for readers the same way [`BTree::checkpoint`] does. If a reader in
    /// another process is still older than the checkpoint, the moves stay in the log and the cut
    /// waits for a later checkpoint.
    pub fn vacuum(&mut self) -> Result<VacuumStats> {
        self.writable()?;
        if !self.writers.is_empty()
            || !self.read_only.is_empty()
            || !self.eng.open_txns().is_empty()
        {
            return Err(Error::Conflict(
                "vacuum needs every transaction in this process to end first; retry".into(),
            ));
        }
        let at = self.publish_stable()?;
        if self.coord.read_horizon()? < at {
            return Err(Error::Conflict(
                "a reader in another process is older than the vacuum; retry".into(),
            ));
        }
        let stats = Vacuum::new(&mut self.eng).run()?;
        self.checkpoint_gated()?;
        Ok(stats)
    }

    /// First LSN of the active log. Tests check that checkpoints truncate the log.
    #[cfg(test)]
    pub(crate) fn log_base(&self) -> u64 {
        self.eng.log_base()
    }

    /// Pages in the file, as the header records them. Tests compare it with the file's length.
    #[cfg(test)]
    pub(crate) fn page_count(&self) -> u64 {
        self.eng.header().page_count
    }

    /// Page size in bytes, as recorded at creation.
    pub fn page_size(&self) -> usize {
        self.eng.header().page_size
    }

    /// Largest accepted key, in bytes.
    pub fn max_key_len(&self) -> usize {
        self.page_size() / 8
    }

    /// Largest accepted value, in bytes.
    pub fn max_value_len(&self) -> usize {
        MAX_VALUE_LEN
    }

    /// Values up to this many bytes are stored inline. Larger ones go to an overflow chain.
    fn inline_value_len(&self) -> usize {
        self.page_size() / 4
    }

    /// Returns the value stored under `key`, if any, as `txn` sees it. Takes no lock. The level
    /// decides the version: the snapshot for serializable and snapshot transactions, and the
    /// newest committed version for read committed. The transaction's own writes are always seen.
    pub fn get(&self, txn: TxnId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        let found = self.visit_value(txn, key, false, &mut |chunk: &[u8]| -> Result<()> {
            out.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(found.then_some(out))
    }

    /// Streams the value stored under `key`, as `txn` sees it, to `visit` in order. An inline value
    /// is passed on as one chunk. An overflow value is passed on as one chunk per page of its chain.
    /// Returns whether the key has a value. The visibility rules are those of [`BTree::get`].
    ///
    /// The whole chain is checked before the first chunk is passed on, so a corrupt chain fails
    /// with an error and `visit` is not called for it. If `visit` returns an error, the stream stops
    /// and that error is returned. `visit` runs with no borrow of the tree's state held, so it may
    /// read the same tree again (`get`, `range`). It cannot write, because writes need `&mut`.
    pub fn get_chunks(
        &self,
        txn: TxnId,
        key: &[u8],
        mut visit: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        self.visit_value(txn, key, true, &mut visit)
    }

    /// Opens an ordered scan of the keys between `lo` and `hi`, as `txn` sees them. Each key is read
    /// through [`BTree::get`], so the visibility rules, the snapshot pin and the overflow handling are
    /// those of point reads. A key with no visible value, or whose visible version is a tombstone, is
    /// skipped. An inverted range yields nothing.
    ///
    /// The cursor borrows this tree shared until it is dropped. Writes, commits, rollbacks and
    /// `begin` take `&mut self`, so the borrow checker refuses them while a cursor is open. Other
    /// cursors and point reads may run beside it. On a read-only handle each step checks the
    /// snapshot pin, and a scan whose snapshot the writer expired fails with [`Error::SnapshotTooOld`].
    ///
    /// A write cannot run while a cursor is open. The program below is refused by the borrow
    /// checker, with error E0502 (the tree is borrowed shared by the cursor, which is used after
    /// the write):
    ///
    /// ```compile_fail,E0502
    /// use std::ops::Bound;
    /// use roomdb_storage::BTree;
    /// let vfs = roomdb_sim::SimVfs::new();
    /// let mut tree = BTree::create(&vfs, "db", 4096, 8).unwrap();
    /// let t = tree.begin().unwrap();
    /// let cursor = tree.range(t, Bound::Unbounded, Bound::Unbounded).unwrap();
    /// tree.put(t, b"k", b"v").unwrap();
    /// drop(cursor);
    /// ```
    ///
    /// The same program compiles once the cursor is dropped before the write. While a cursor is
    /// open, a point read and a second cursor are allowed:
    ///
    /// ```
    /// use std::ops::Bound;
    /// use roomdb_storage::BTree;
    /// let vfs = roomdb_sim::SimVfs::new();
    /// let mut tree = BTree::create(&vfs, "db", 4096, 8).unwrap();
    /// let t = tree.begin().unwrap();
    /// let cursor = tree.range(t, Bound::Unbounded, Bound::Unbounded).unwrap();
    /// assert_eq!(tree.get(t, b"k").unwrap(), None);
    /// let second = tree.range(t, Bound::Unbounded, Bound::Unbounded).unwrap();
    /// drop((cursor, second));
    /// tree.put(t, b"k", b"v").unwrap();
    /// tree.commit(t).unwrap();
    /// ```
    pub fn range(
        &self,
        txn: TxnId,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
    ) -> Result<RangeCursor<'_, V>> {
        self.check_scan(txn)?;
        // A serializable scan records its range before its first read, so a later write inside
        // the range (a phantom) creates the same dependency a point read would. Read-only handles
        // track nothing. Other levels record no range.
        if !self.is_read_only() && self.isolation_of(txn) == Isolation::Serializable {
            self.ssi.borrow_mut().read_range(txn, lo, hi);
        }
        Ok(RangeCursor::new(
            self,
            txn,
            lo.map(<[u8]>::to_vec),
            hi.map(<[u8]>::to_vec),
        ))
    }

    /// Returns the first key in the tree above `lo` (at or above it, for an included bound), or
    /// `None`. The key may have no value visible to `txn`: the caller reads it with [`BTree::get`]
    /// and skips it if so. On a read-only handle the snapshot is used, and the pin is checked after
    /// the search, so a search the writer's expiry overtook is never returned.
    pub(crate) fn seek_key(&self, txn: TxnId, lo: Bound<&[u8]>) -> Result<Option<Vec<u8>>> {
        self.check_scan(txn)?;
        #[cfg(test)]
        run_read_hook(ReadPoint::BeforeSeek);
        let found = self.seek_from_root(lo, self.view_of(txn));
        // The pin is checked after the search whatever it found. A search that the writer's expiry
        // overtook can fail with a corruption error, and that must be reported as an expiry.
        if self.is_read_only() {
            self.check_pin()?;
        }
        found
    }

    /// The checks a read in `txn` makes before it reads, as in `visit_value`. On a read-only handle
    /// the snapshot must be open and its pin must hold. On a writable handle the transaction must be
    /// live and not doomed.
    fn check_scan(&self, txn: TxnId) -> Result<()> {
        if self.is_read_only() {
            if self.expired_snapshots.contains_key(&txn) {
                return Err(Error::SnapshotTooOld);
            }
            if !self.read_only.contains(&txn) {
                return Err(Error::NoTransaction);
            }
            return self.check_pin();
        }
        self.check_alive_now(txn)?;
        self.eng.last_of(txn)?;
        self.check_not_doomed(txn)
    }

    /// Fails with `SnapshotTooOld` unless this read-only handle's shared pin still holds. A pin the
    /// writer has expired fails the read. The snapshots are ended by the next `&mut` call (see
    /// `sync_pin`), so a read never changes the handle's bookkeeping.
    fn check_pin(&self) -> Result<()> {
        match self.published {
            Some(held) if self.coord.pin_valid(held) => Ok(()),
            _ => Err(Error::SnapshotTooOld),
        }
    }

    fn seek_from_root(&self, lo: Bound<&[u8]>, view: View) -> Result<Option<Vec<u8>>> {
        let root = self.eng.header_at(view)?.root;
        self.seek_from(root, lo, view)
    }

    /// The first key above `lo` in the subtree at `id`, or `None`. Separator `i` is the smallest key
    /// of child `i + 1`, so the children before the one `lo` falls in hold no key above `lo`.
    fn seek_from(&self, id: PageId, lo: Bound<&[u8]>, view: View) -> Result<Option<Vec<u8>>> {
        match self.load(id, view)? {
            Node::Leaf { keys, .. } => {
                let first = keys.partition_point(|k| below_lower(k.as_slice(), lo));
                Ok(keys.into_iter().nth(first))
            }
            Node::Internal { seps, children } => {
                let start = match lo {
                    Bound::Unbounded => 0,
                    Bound::Included(k) | Bound::Excluded(k) => {
                        seps.partition_point(|s| s.as_slice() <= k)
                    }
                };
                for &child in &children[start..] {
                    if let Some(key) = self.seek_from(child, lo, view)? {
                        return Ok(Some(key));
                    }
                }
                Ok(None)
            }
        }
    }

    /// Passes the value of `key` that `txn` sees to `visit`, chunk by chunk. Returns whether there is
    /// a value. `checked` validates an overflow chain before its first chunk is passed on.
    fn visit_value(
        &self,
        txn: TxnId,
        key: &[u8],
        checked: bool,
        visit: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        if self.is_read_only() {
            if self.expired_snapshots.contains_key(&txn) {
                return Err(Error::SnapshotTooOld);
            }
            if self.read_only.contains(&txn) {
                return self.read_snapshot(txn, key, checked, visit);
            }
            // A read-only handle has no transactions of its own, only snapshots.
            return Err(Error::NoTransaction);
        }
        self.check_alive_now(txn)?;
        if self.read_only.contains(&txn) {
            return self.read_snapshot(txn, key, checked, visit);
        }
        // Reads take no lock. The level decides which version is visible.
        self.check_not_doomed(txn)?;
        let located = match self.isolation_of(txn) {
            Isolation::Serializable => self.snapshot_locate(txn, View::Current, key)?,
            level => self.locate_at(txn, View::Current, key, level)?.0,
        };
        deliver(&self.eng, View::Current, located, checked, visit)
    }

    /// Passes the value of `key` in a snapshot to `visit`. On a read-only handle the shared pin must
    /// hold before and after the read, and before each chunk is passed on. If the writer expired it,
    /// every snapshot of the handle ends and the read fails, so a page the checkpoint overwrote is
    /// never returned.
    fn read_snapshot(
        &self,
        txn: TxnId,
        key: &[u8],
        checked: bool,
        visit: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        if !self.is_read_only() {
            self.check_not_doomed(txn)?;
            let located = self.snapshot_locate(txn, View::Current, key)?;
            return deliver(&self.eng, View::Current, located, checked, visit);
        }
        let Some(held) = self.published else {
            return Err(Error::SnapshotTooOld);
        };
        if !self.coord.pin_valid(held) {
            return Err(Error::SnapshotTooOld);
        }
        #[cfg(test)]
        run_read_hook(ReadPoint::BeforeRead);
        // Every page is rebuilt as of this snapshot's own LSN, which the view names, so no other
        // snapshot open on this handle is consulted.
        let view = View::Snapshot(txn);
        let located = self.snapshot_locate(txn, view, key);
        let mut expired = false;
        let result = match located {
            Err(e) => Err(e),
            Ok(located) => {
                // A chunk is passed on only if the pin held when its page was read.
                let coord = &self.coord;
                let mut gated = |chunk: &[u8]| -> Result<()> {
                    if !coord.pin_valid(held) {
                        expired = true;
                        return Err(Error::SnapshotTooOld);
                    }
                    visit(chunk)
                };
                deliver(&self.eng, view, located, checked, &mut gated)
            }
        };
        #[cfg(test)]
        run_read_hook(ReadPoint::AfterRead);
        if expired || !self.coord.pin_valid(held) {
            return Err(Error::SnapshotTooOld);
        }
        result
    }

    /// Locates the version of `key` that a serializable transaction reads. The read is recorded as a
    /// dependency, and it is refused if the dependency makes a pivot. See [`Isolation::Serializable`].
    fn snapshot_locate(&self, reader: TxnId, view: View, key: &[u8]) -> Result<Option<Located>> {
        self.eng.last_of(reader)?;
        self.ssi.borrow_mut().read(reader, key);
        // Versions the reader cannot see were written after it began: they are the
        // dependencies its read creates.
        let (located, skipped) = self.locate_at(reader, view, key, Isolation::Serializable)?;
        let pivots = self.ssi.borrow_mut().overwritten(reader, &skipped);
        let refused = self.ssi.borrow_mut().resolve(reader, &pivots);
        if refused {
            self.ssi.borrow_mut().doom(reader, Doom::Pivot);
            return Err(serialization_failure(reader));
        }
        Ok(located)
    }

    /// Finds the version of `key` that `reader` sees at `level`, and the writers of the versions it
    /// skipped. Walks the versions from newest to oldest and stops at the first visible one. The
    /// result is where its value is: inline, or the first page of its overflow chain. A tombstone,
    /// or no version at all, gives `None`.
    fn locate_at(
        &self,
        reader: TxnId,
        view: View,
        key: &[u8],
        level: Isolation,
    ) -> Result<(Option<Located>, Vec<TxnId>)> {
        self.eng.last_of(reader)?;
        let mut skipped = Vec::new();
        let mut located = None;
        if let Some(mut stored) = self.stored_of(key, view)? {
            loop {
                let (header, payload) = tuple::decode(&stored)?;
                if self.is_visible(reader, header.writer, level) {
                    located = if header.tombstone {
                        None
                    } else if header.overflow == 0 {
                        Some(Located::Inline(payload.to_vec()))
                    } else {
                        Some(Located::Chain(header.overflow))
                    };
                    break;
                }
                skipped.push(header.writer);
                if header.undo == 0 {
                    break;
                }
                stored = self.eng.read_undo(header.undo, view)?;
            }
        }
        Ok((located, skipped))
    }

    /// The value a version holds: its payload when inline, or the contents of its overflow chain.
    fn payload_of(&self, header: &TupleHeader, payload: &[u8], view: View) -> Result<Vec<u8>> {
        if header.overflow == 0 {
            Ok(payload.to_vec())
        } else {
            overflow::read_chain(&self.eng, view, header.overflow)
        }
    }

    /// Whether a version written by `writer` is visible to `reader` at `level`. The snapshot
    /// levels see the versions committed before the reader began. Read committed sees every
    /// version committed by now. Either way the reader sees its own writes.
    fn is_visible(&self, reader: TxnId, writer: TxnId, level: Isolation) -> bool {
        match level {
            Isolation::ReadCommitted => {
                writer == reader || self.eng.committed_before(writer, u64::MAX)
            }
            Isolation::Serializable | Isolation::Snapshot => self.eng.visible_to(reader, writer),
        }
    }

    /// Fails if the transaction was doomed. It must roll back. Doom comes from the serializability
    /// check, and from the first-committer check at the snapshot level.
    fn check_not_doomed(&self, txn: TxnId) -> Result<()> {
        match self.ssi.borrow().doom_reason(txn) {
            Some(reason) => Err(doom_failure(txn, reason)),
            None => Ok(()),
        }
    }

    /// Snapshot isolation's rule: a write fails if the key's current version was written by a
    /// transaction this one cannot see, which means it changed after this one began. Read
    /// committed has no such rule. A failure dooms the transaction, so it cannot commit later.
    fn check_first_committer(&mut self, txn: TxnId, key: &[u8]) -> Result<()> {
        if self.isolation_of(txn) == Isolation::ReadCommitted {
            return Ok(());
        }
        let Some(stored) = self.stored_of(key, View::Current)? else {
            return Ok(());
        };
        let (header, _) = tuple::decode(&stored)?;
        if header.writer != txn && !self.eng.visible_to(txn, header.writer) {
            self.ssi.get_mut().doom(txn, Doom::FirstCommitter);
            return Err(Error::Conflict(format!(
                "transaction {txn}: the key changed after it began"
            )));
        }
        Ok(())
    }

    /// Records a write for the serializability check. If it completes a pivot, the
    /// transaction is doomed. Only serializable transactions record writes.
    fn note_write(&mut self, txn: TxnId, key: &[u8]) -> Result<()> {
        if self.isolation_of(txn) != Isolation::Serializable {
            return Ok(());
        }
        let pivots = self.ssi.get_mut().wrote(txn, key);
        if self.ssi.get_mut().resolve(txn, &pivots) {
            self.ssi.get_mut().doom(txn, Doom::Pivot);
            return Err(serialization_failure(txn));
        }
        Ok(())
    }

    /// Inserts `key`, or replaces its value. Locks the key for `txn`.
    pub fn put(&mut self, txn: TxnId, key: &[u8], value: &[u8]) -> Result<()> {
        self.writable()?;
        self.check_alive(txn)?;
        if self.read_only.contains(&txn) {
            return Err(Error::ReadOnlyTransaction);
        }
        if key.len() > self.max_key_len() {
            return Err(Error::KeyTooLarge {
                len: key.len(),
                max: self.max_key_len(),
            });
        }
        if value.len() > self.max_value_len() {
            return Err(Error::ValueTooLarge {
                len: value.len(),
                max: self.max_value_len(),
            });
        }
        self.check_not_doomed(txn)?;
        self.lock(txn, key)?;
        self.check_first_committer(txn, key)?;
        let old = self.stored_of(key, View::Current)?;
        let start = self.eng.last_of(txn)?;
        if let Err(e) = self.write_version(txn, key, value, false, &old) {
            self.undo_to(txn, start)?;
            return Err(e);
        }
        self.eng.log_op(txn, key, old, start)?;
        self.note_write(txn, key)?;
        self.maybe_purge(false)?;
        self.maybe_checkpoint()
    }

    /// Removes `key`. Returns whether it was present. Locks the key for `txn`.
    ///
    /// The entry stays as a tombstone version, so the old value remains reachable
    /// through the undo area.
    pub fn delete(&mut self, txn: TxnId, key: &[u8]) -> Result<bool> {
        self.writable()?;
        self.check_alive(txn)?;
        if self.read_only.contains(&txn) {
            return Err(Error::ReadOnlyTransaction);
        }
        self.check_not_doomed(txn)?;
        if self.isolation_of(txn) == Isolation::Serializable {
            self.ssi.get_mut().read(txn, key);
        }
        self.lock(txn, key)?;
        self.check_first_committer(txn, key)?;
        let old = self.stored_of(key, View::Current)?;
        match &old {
            None => return Ok(false),
            Some(stored) if tuple::decode(stored)?.0.tombstone => return Ok(false),
            Some(_) => {}
        }
        let start = self.eng.last_of(txn)?;
        if let Err(e) = self.write_version(txn, key, &[], true, &old) {
            self.undo_to(txn, start)?;
            return Err(e);
        }
        self.eng.log_op(txn, key, old, start)?;
        self.note_write(txn, key)?;
        self.maybe_purge(false)?;
        self.maybe_checkpoint()?;
        Ok(true)
    }

    /// Marks the point that a statement of `txn` starts at. Writes nothing and takes no lock.
    /// Pass the mark to [`BTree::rollback_to`] to undo the writes made after it.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnlyDatabase`] on a read-only handle, [`Error::ReadOnlyTransaction`] for a
    /// read-only transaction, [`Error::TransactionTooOld`] when the age limit ended `txn`, and
    /// [`Error::NoTransaction`] when `txn` is not open.
    pub fn mark(&mut self, txn: TxnId) -> Result<StatementMark> {
        self.writable()?;
        self.check_alive(txn)?;
        if self.read_only.contains(&txn) {
            return Err(Error::ReadOnlyTransaction);
        }
        let lsn = self.eng.last_of(txn)?;
        Ok(StatementMark::new(txn, lsn))
    }

    /// Undoes the writes that `txn` made after `mark` was taken, and keeps the writes made before
    /// it. Each key's stored entry goes back to the bytes it had at the mark, so the entries that
    /// [`BTree::entries`] returns are the same, and [`BTree::check`] still holds. The page layout is
    /// not restored: a split that an undone write caused stays. The transaction stays open and can
    /// go on writing.
    ///
    /// Rolling back to a mark also undoes the writes after it that are still in effect. A mark
    /// inside a span that an earlier rollback already undid restores nothing in that span.
    ///
    /// What is not undone: the key locks that the undone writes took stay held until `txn` ends, so
    /// another transaction still gets `Conflict` on those keys. Reads recorded for serializability
    /// stay recorded, and a doom stays in force, so a doomed transaction still cannot read, write or
    /// commit. These keep the check conservative: they can refuse more than a standard serializable
    /// check would, and never less.
    ///
    /// The mark must come from `txn`. A mark of another transaction, or of a transaction that is no
    /// longer open, is refused with [`Error::NoTransaction`].
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnlyDatabase`] on a read-only handle, [`Error::ReadOnlyTransaction`] for a
    /// read-only transaction, [`Error::TransactionTooOld`] when the age limit ended `txn` (its
    /// writes were already undone then), and [`Error::NoTransaction`] as above.
    pub fn rollback_to(&mut self, txn: TxnId, mark: StatementMark) -> Result<()> {
        self.writable()?;
        if mark.txn() != txn {
            return Err(Error::NoTransaction);
        }
        self.check_alive(txn)?;
        if self.read_only.contains(&txn) {
            return Err(Error::ReadOnlyTransaction);
        }
        self.eng.last_of(txn)?;
        self.undo_to(txn, mark.lsn())
    }

    /// Every live entry, in key order. Intended for tests and tools; reads the whole
    /// tree without taking locks, so call it with no conflicting transaction open.
    pub fn entries(&mut self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let root = self.eng.header().root;
        self.collect(root, &mut out)?;
        Ok(out)
    }

    /// Verifies structure: key order, separator bounds, uniform leaf depth, non-empty
    /// nodes, valid tuple headers, and that every page is reachable or on the free list.
    pub fn check(&mut self) -> Result<()> {
        let root = self.eng.header().root;
        let mut seen = BTreeSet::new();
        seen.insert(0);
        let mut leaf_depth = None;
        self.check_node(root, None, None, 0, true, &mut seen, &mut leaf_depth)?;
        for id in self.eng.free_list()? {
            if !seen.insert(id) {
                return Err(Error::Corrupt(format!(
                    "page {id} is both reachable and free"
                )));
            }
        }
        let mut chains = Vec::new();
        for (_, stored) in self.raw_entries()? {
            for (_, header, _) in self.version_locations(&stored)? {
                if header.overflow != 0 {
                    chains.extend(overflow::chain_pages(
                        &self.eng,
                        View::Current,
                        header.overflow,
                    )?);
                }
            }
        }
        for id in chains {
            if !seen.insert(id) {
                return Err(Error::Corrupt(format!("overflow page {id} is also in use")));
            }
        }
        let undo = self.eng.undo_pages()?;
        if undo.len() as u64 != self.eng.header().undo_pages {
            return Err(Error::Corrupt(format!(
                "header counts {} undo pages but the chain holds {}",
                self.eng.header().undo_pages,
                undo.len()
            )));
        }
        for id in undo {
            if !seen.insert(id) {
                return Err(Error::Corrupt(format!("undo page {id} is also in use")));
            }
        }
        let count = self.eng.header().page_count;
        if seen.len() as u64 != count {
            return Err(Error::Corrupt(format!(
                "{} of {count} pages are neither reachable nor free",
                count as i64 - seen.len() as i64
            )));
        }
        Ok(())
    }

    /// The transaction that last wrote `key`, including a tombstone. Reads the header only.
    #[cfg(test)]
    pub(crate) fn writer_of(&mut self, key: &[u8]) -> Result<Option<TxnId>> {
        Ok(match self.stored_of(key, View::Current)? {
            Some(stored) => Some(tuple::decode(&stored)?.0.writer),
            None => None,
        })
    }

    /// Every version of `key`, newest first, following undo pointers. Tests use it to
    /// check the version store.
    #[cfg(test)]
    pub(crate) fn version_chain(&mut self, key: &[u8]) -> Result<Vec<(TupleHeader, Vec<u8>)>> {
        let mut out = Vec::new();
        let Some(mut stored) = self.stored_of(key, View::Current)? else {
            return Ok(out);
        };
        loop {
            let (header, payload) = tuple::decode(&stored)?;
            out.push((header, self.payload_of(&header, payload, View::Current)?));
            if header.undo == 0 {
                return Ok(out);
            }
            stored = self.eng.read_undo(header.undo, View::Current)?;
        }
    }

    /// Reclaims versions that no snapshot can read, and frees undo pages left empty.
    ///
    /// The horizon comes from the coordination file: the oldest snapshot of any live
    /// process, capped at the stable LSN. A version can go once a newer one committed
    /// before the horizon: every snapshot taken at or after the horizon sees that newer
    /// one or something newer. Keys locked by an open transaction keep their chains, so
    /// it can still roll back.
    ///
    /// Purge runs as one transaction with nothing interleaved, so a crash mid-purge
    /// undoes it cleanly.
    pub fn purge(&mut self) -> Result<PurgeStats> {
        self.writable()?;
        // Expiring a transaction below ends it, which can ask for another purge. That one would
        // only repeat this one, so it is skipped.
        if self.purging {
            return Ok(PurgeStats::default());
        }
        self.purging = true;
        let stats = self.reclaim();
        self.purging = false;
        stats
    }

    fn reclaim(&mut self) -> Result<PurgeStats> {
        self.expire_transactions()?;
        // Every running transaction may read an old version, snapshot or not. This includes
        // read-committed transactions, which never need a version older than the newest
        // committed one. Keeping extra versions for them is conservative, not a correctness
        // issue: a key they could read is either locked (and skipped below) or has a committed head.
        let readers: Vec<TxnId> = self.ssi.get_mut().active();
        let horizon = self.coord.purge_horizon()?;
        let mut stats = PurgeStats::default();
        let txn = self.eng.begin()?;

        for (key, stored) in self.raw_entries()? {
            if self.locks.contains_key(&key) {
                continue;
            }
            let versions = self.version_locations(&stored)?;
            // Everyone sees the delete: the key can go, with its whole history.
            if versions[0].1.tombstone && self.eng.committed_before(versions[0].1.writer, horizon) {
                for (_, header, _) in &versions {
                    if header.overflow != 0 {
                        overflow::free_chain(&mut self.eng, txn, header.overflow)?;
                    }
                }
                self.remove_physical(txn, &key)?;
                stats.keys_removed += 1;
                stats.versions_cut += versions.len() - 1;
                continue;
            }
            // A version is needed if it is the head, or the newest one visible to an
            // open snapshot. Future snapshots see the head.
            let mut needed = vec![false; versions.len()];
            needed[0] = true;
            for &reader in &readers {
                if let Some(i) = versions
                    .iter()
                    .position(|(_, h, _)| self.eng.committed_before(h.writer, reader))
                {
                    needed[i] = true;
                }
            }
            let kept: Vec<usize> = (0..versions.len()).filter(|&i| needed[i]).collect();
            stats.versions_cut += versions.len() - kept.len();
            for (i, (_, header, _)) in versions.iter().enumerate() {
                if !needed[i] && header.overflow != 0 {
                    overflow::free_chain(&mut self.eng, txn, header.overflow)?;
                }
            }
            // Relink the kept versions, each to the next one kept.
            for (pos, &i) in kept.iter().enumerate() {
                let want = match kept.get(pos + 1) {
                    None => 0,
                    Some(&j) => match versions[j].0 {
                        Loc::Undo(ptr) => ptr,
                        Loc::Entry => return Err(corrupt("head version named as an older one")),
                    },
                };
                // A version everyone can see is frozen, so its writer need not be remembered.
                let (loc, header, payload) = versions[i].clone();
                let freeze =
                    header.writer != FROZEN && self.eng.committed_before(header.writer, horizon);
                if header.undo != want || freeze {
                    let relinked = TupleHeader {
                        undo: want,
                        writer: if freeze { FROZEN } else { header.writer },
                        ..header
                    };
                    self.write_at(txn, &key, loc, &tuple::encode(relinked, &payload))?;
                }
            }
        }

        // Undo pages that still hold a reachable record must stay; the rest go.
        let mut reachable_pages = BTreeSet::new();
        let mut referenced = BTreeSet::new();
        for (_, stored) in self.raw_entries()? {
            for (loc, header, _) in self.version_locations(&stored)? {
                referenced.insert(header.writer);
                if let Loc::Undo(ptr) = loc {
                    reachable_pages.insert(undo_page_of(ptr));
                }
            }
        }
        let pages = self.eng.undo_pages()?;
        if !pages.is_empty() && pages.iter().all(|page| !reachable_pages.contains(page)) {
            // Nothing in the chain is reachable, the tail included. Free the whole chain, so no
            // undo page is left at the end of the file. The next append starts a new page.
            for page in pages {
                self.eng.free(txn, page)?;
                stats.undo_pages_freed += 1;
            }
            self.eng.clear_undo_chain(txn)?;
        } else if let Some((&tail, older)) = pages.split_first() {
            let mut kept = vec![tail];
            let mut freed = Vec::new();
            for &page in older {
                if reachable_pages.contains(&page) {
                    kept.push(page);
                } else {
                    freed.push(page);
                }
            }
            for (k, &page) in kept.iter().enumerate() {
                let next = kept.get(k + 1).copied().unwrap_or(0);
                self.eng.set_undo_prev(txn, page, next)?;
            }
            for page in freed {
                self.eng.free(txn, page)?;
                stats.undo_pages_freed += 1;
            }
            self.eng.set_undo_page_count(txn, kept.len() as u64)?;
        }

        self.eng.commit(txn)?;
        // The purge transaction's own entry is forgotten here too, since nothing refers to it.
        let before = self.eng.commit_table_len();
        self.eng.forget_commits(&referenced);
        stats.commits_forgotten = before - self.eng.commit_table_len();
        Ok(stats)
    }

    /// Each version in a chain, newest first, with where it is stored and its payload.
    fn version_locations(&mut self, stored: &[u8]) -> Result<Vec<(Loc, TupleHeader, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut loc = Loc::Entry;
        let mut bytes = stored.to_vec();
        loop {
            let (header, payload) = tuple::decode(&bytes)?;
            out.push((loc, header, payload.to_vec()));
            if header.undo == 0 {
                return Ok(out);
            }
            loc = Loc::Undo(header.undo);
            bytes = self.eng.read_undo(header.undo, View::Current)?;
        }
    }

    /// Writes new bytes for a version stored at `loc`. The length must not change.
    fn write_at(&mut self, txn: TxnId, key: &[u8], loc: Loc, bytes: &[u8]) -> Result<()> {
        match loc {
            Loc::Entry => self.put_stored(txn, key, bytes),
            Loc::Undo(ptr) => self.eng.rewrite_undo(txn, ptr, bytes),
        }
    }

    /// Every stored entry, including tombstones, in key order.
    fn raw_entries(&mut self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let root = self.eng.header().root;
        self.collect_raw(root, &mut out)?;
        Ok(out)
    }

    fn collect_raw(&mut self, id: PageId, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        match self.load(id, View::Current)? {
            Node::Leaf { keys, values } => out.extend(keys.into_iter().zip(values)),
            Node::Internal { children, .. } => {
                for child in children {
                    self.collect_raw(child, out)?;
                }
            }
        }
        Ok(())
    }

    /// Takes the key's lock for `txn`, or fails if another open transaction holds it.
    fn lock(&mut self, txn: TxnId, key: &[u8]) -> Result<()> {
        self.eng.last_of(txn)?;
        match self.locks.get(key) {
            Some(&owner) if owner != txn => Err(Error::Conflict(format!(
                "key is locked by transaction {owner}"
            ))),
            Some(_) => Ok(()),
            None => {
                self.locks.insert(key.to_vec(), txn);
                self.held.entry(txn).or_default().push(key.to_vec());
                Ok(())
            }
        }
    }

    fn release(&mut self, txn: TxnId) {
        for key in self.held.remove(&txn).unwrap_or_default() {
            if self.locks.get(&key) == Some(&txn) {
                self.locks.remove(&key);
            }
        }
    }

    /// Undoes a transaction's records back to `stop`, which the caller marks as the
    /// point before a failed operation. Only that operation's records lie after it.
    fn undo_to(&mut self, txn: TxnId, stop: Lsn) -> Result<()> {
        let last = self.eng.last_of(txn)?;
        self.undo_chain(txn, last, stop)?;
        self.eng.reload_header()
    }

    /// Walks a transaction's records from `from` back to `stop` (exclusive), undoing
    /// each one. Operations already completed are skipped in one step, because their
    /// `Op` record points past their physical changes.
    ///
    /// The walk stops at the first position at or below `stop`, not only at `stop`. A compensation
    /// record can jump past `stop` (its `undo_next` is an earlier record), so an exact-match stop
    /// would carry on and undo records before `stop`. Positions only decrease along the walk, so
    /// this stops at `stop` whenever `stop` is on the chain, and it never goes below it.
    fn undo_chain(&mut self, txn: TxnId, from: Lsn, stop: Lsn) -> Result<()> {
        let mut next = from;
        while next > stop {
            match self.eng.read_record(next)? {
                Record::Begin { .. } => break,
                Record::Update {
                    prev,
                    page,
                    offset,
                    before,
                    ..
                } => {
                    self.eng.undo_physical(txn, page, offset, &before, prev)?;
                    next = prev;
                }
                Record::Clr { undo_next, .. } | Record::Compensate { undo_next, .. } => {
                    next = undo_next;
                }
                Record::Op { prev, key, old, .. } => {
                    self.apply_inverse(txn, &key, old)?;
                    self.eng.log_compensate(txn, prev)?;
                    next = prev;
                }
                other => {
                    return Err(corrupt(format!(
                        "undo of transaction {txn} reached {other:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Runs the inverse of a key operation. `old` is the stored version the operation
    /// replaced, restored exactly; `None` means the key had no entry, so it is removed.
    fn apply_inverse(&mut self, txn: TxnId, key: &[u8], old: Option<Vec<u8>>) -> Result<()> {
        let current = self.stored_of(key, View::Current)?;
        let restored = match &old {
            Some(stored) => tuple::decode(stored)?.0.overflow,
            None => 0,
        };
        match old {
            Some(stored) => self.put_stored(txn, key, &stored)?,
            None => {
                self.remove_physical(txn, key)?;
            }
        }
        if let Some(stored) = current {
            let dropped = tuple::decode(&stored)?.0.overflow;
            if dropped != 0 && dropped != restored {
                overflow::free_chain(&mut self.eng, txn, dropped)?;
            }
        }
        Ok(())
    }

    /// Writes a new version of `key`. The superseded version, if any, goes to the undo
    /// area first, and the new header points at it.
    fn write_version(
        &mut self,
        txn: TxnId,
        key: &[u8],
        payload: &[u8],
        tombstone: bool,
        old: &Option<Vec<u8>>,
    ) -> Result<()> {
        let undo = match old {
            Some(stored) => self.eng.append_undo(txn, stored)?,
            None => 0,
        };
        let (inline, overflow) = if payload.len() > self.inline_value_len() {
            (&[][..], overflow::write_chain(&mut self.eng, txn, payload)?)
        } else {
            (payload, 0)
        };
        let header = TupleHeader {
            writer: txn,
            tombstone,
            undo,
            overflow,
        };
        let stored = tuple::encode(header, inline);
        self.put_stored(txn, key, &stored)
    }

    /// The stored entry (header and payload) for `key`, if the tree has one.
    fn stored_of(&self, key: &[u8], view: View) -> Result<Option<Vec<u8>>> {
        let mut id = self.eng.header_at(view)?.root;
        loop {
            match self.load(id, view)? {
                Node::Leaf { keys, values } => {
                    return Ok(keys
                        .binary_search_by(|k| k.as_slice().cmp(key))
                        .ok()
                        .map(|i| values[i].clone()));
                }
                Node::Internal { seps, children } => {
                    id = children[seps.partition_point(|s| s.as_slice() <= key)];
                }
            }
        }
    }

    /// Inserts already-encoded stored bytes for `key`, replacing any existing entry.
    fn put_stored(&mut self, txn: TxnId, key: &[u8], stored: &[u8]) -> Result<()> {
        let root = self.eng.header().root;
        if let Some(split) = self.insert_at(txn, root, key, stored)? {
            let new_root = self.eng.allocate(txn)?;
            let node = Node::Internal {
                seps: vec![split.sep],
                children: vec![root, split.right],
            };
            self.eng
                .write(txn, new_root, node.encode(self.page_size()))?;
            self.eng.set_root(txn, new_root)?;
        }
        Ok(())
    }

    /// Removes the entry for `key` from the tree, freeing pages that empty out.
    /// Used only to undo an insert, and to finish the tree after that.
    fn remove_physical(&mut self, txn: TxnId, key: &[u8]) -> Result<bool> {
        let root = self.eng.header().root;
        let removal = self.delete_at(txn, root, key)?;
        if !removal.found {
            return Ok(false);
        }
        if removal.empty {
            // The root freed itself. The tree still needs a root, so start a fresh empty leaf.
            let id = self.eng.allocate(txn)?;
            let leaf = Node::Leaf {
                keys: Vec::new(),
                values: Vec::new(),
            };
            self.eng.write(txn, id, leaf.encode(self.page_size()))?;
            self.eng.set_root(txn, id)?;
        }
        self.collapse_root(txn)?;
        Ok(true)
    }

    fn load(&self, id: PageId, view: View) -> Result<Node> {
        Node::decode(&self.eng.read(id, view)?)
    }

    fn insert_at(
        &mut self,
        txn: TxnId,
        id: PageId,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<Split>> {
        match self.load(id, View::Current)? {
            Node::Leaf {
                mut keys,
                mut values,
            } => {
                match keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                    Ok(i) => values[i] = value.to_vec(),
                    Err(i) => {
                        keys.insert(i, key.to_vec());
                        values.insert(i, value.to_vec());
                    }
                }
                self.store_leaf(txn, id, keys, values)
            }
            Node::Internal {
                mut seps,
                mut children,
            } => {
                let idx = seps.partition_point(|s| s.as_slice() <= key);
                let Some(split) = self.insert_at(txn, children[idx], key, value)? else {
                    return Ok(None);
                };
                seps.insert(idx, split.sep);
                children.insert(idx + 1, split.right);
                self.store_internal(txn, id, seps, children)
            }
        }
    }

    fn store_leaf(
        &mut self,
        txn: TxnId,
        id: PageId,
        mut keys: Vec<Vec<u8>>,
        mut values: Vec<Vec<u8>>,
    ) -> Result<Option<Split>> {
        let page_size = self.page_size();
        if Node::leaf_len(&keys, &values) <= page_size {
            self.eng
                .write(txn, id, Node::Leaf { keys, values }.encode(page_size))?;
            return Ok(None);
        }
        let sizes: Vec<usize> = keys
            .iter()
            .zip(&values)
            .map(|(k, v)| Node::leaf_entry_len(k, v))
            .collect();
        let at = split_leaf(&sizes, page_size)?;
        let right_keys = keys.split_off(at);
        let right_values = values.split_off(at);
        let sep = right_keys[0].clone();
        let right = self.eng.allocate(txn)?;
        self.eng
            .write(txn, id, Node::Leaf { keys, values }.encode(page_size))?;
        self.eng.write(
            txn,
            right,
            Node::Leaf {
                keys: right_keys,
                values: right_values,
            }
            .encode(page_size),
        )?;
        Ok(Some(Split { sep, right }))
    }

    fn store_internal(
        &mut self,
        txn: TxnId,
        id: PageId,
        mut seps: Vec<Vec<u8>>,
        mut children: Vec<PageId>,
    ) -> Result<Option<Split>> {
        let page_size = self.page_size();
        if Node::internal_len(&seps) <= page_size {
            self.eng
                .write(txn, id, Node::Internal { seps, children }.encode(page_size))?;
            return Ok(None);
        }
        let sizes: Vec<usize> = seps.iter().map(|s| Node::sep_entry_len(s)).collect();
        let m = split_internal(&sizes, page_size)?;
        let mut right_seps = seps.split_off(m);
        let promoted = right_seps.remove(0);
        let right_children = children.split_off(m + 1);
        let right = self.eng.allocate(txn)?;
        self.eng
            .write(txn, id, Node::Internal { seps, children }.encode(page_size))?;
        self.eng.write(
            txn,
            right,
            Node::Internal {
                seps: right_seps,
                children: right_children,
            }
            .encode(page_size),
        )?;
        Ok(Some(Split {
            sep: promoted,
            right,
        }))
    }

    fn delete_at(&mut self, txn: TxnId, id: PageId, key: &[u8]) -> Result<Removal> {
        match self.load(id, View::Current)? {
            Node::Leaf {
                mut keys,
                mut values,
            } => {
                let Ok(i) = keys.binary_search_by(|k| k.as_slice().cmp(key)) else {
                    return Ok(Removal {
                        found: false,
                        empty: false,
                    });
                };
                keys.remove(i);
                values.remove(i);
                if keys.is_empty() {
                    self.eng.free(txn, id)?;
                    return Ok(Removal {
                        found: true,
                        empty: true,
                    });
                }
                let page_size = self.page_size();
                self.eng
                    .write(txn, id, Node::Leaf { keys, values }.encode(page_size))?;
                Ok(Removal {
                    found: true,
                    empty: false,
                })
            }
            Node::Internal {
                mut seps,
                mut children,
            } => {
                let idx = seps.partition_point(|s| s.as_slice() <= key);
                let removal = self.delete_at(txn, children[idx], key)?;
                if !removal.found || !removal.empty {
                    return Ok(removal);
                }
                // The emptied child is gone. Drop its pointer and the separator that bounded it.
                if idx == 0 {
                    children.remove(0);
                    if !seps.is_empty() {
                        seps.remove(0);
                    }
                } else {
                    children.remove(idx);
                    seps.remove(idx - 1);
                }
                if children.is_empty() {
                    self.eng.free(txn, id)?;
                    return Ok(Removal {
                        found: true,
                        empty: true,
                    });
                }
                let page_size = self.page_size();
                self.eng
                    .write(txn, id, Node::Internal { seps, children }.encode(page_size))?;
                Ok(Removal {
                    found: true,
                    empty: false,
                })
            }
        }
    }

    /// Replaces an internal root that has a single child with that child.
    fn collapse_root(&mut self, txn: TxnId) -> Result<()> {
        loop {
            let root = self.eng.header().root;
            match self.load(root, View::Current)? {
                Node::Internal { children, .. } if children.len() == 1 => {
                    self.eng.free(txn, root)?;
                    self.eng.set_root(txn, children[0])?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn collect(&mut self, id: PageId, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        match self.load(id, View::Current)? {
            Node::Leaf { keys, values } => {
                for (key, stored) in keys.into_iter().zip(values) {
                    let (header, payload) = tuple::decode(&stored)?;
                    if !header.tombstone {
                        out.push((key, self.payload_of(&header, payload, View::Current)?));
                    }
                }
            }
            Node::Internal { children, .. } => {
                for child in children {
                    self.collect(child, out)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_node(
        &mut self,
        id: PageId,
        lo: Option<Vec<u8>>,
        hi: Option<Vec<u8>>,
        depth: usize,
        is_root: bool,
        seen: &mut BTreeSet<PageId>,
        leaf_depth: &mut Option<usize>,
    ) -> Result<()> {
        if !seen.insert(id) {
            return Err(Error::Corrupt(format!(
                "page {id} is referenced more than once"
            )));
        }
        let within =
            |k: &[u8]| lo.as_deref().is_none_or(|l| k >= l) && hi.as_deref().is_none_or(|h| k < h);
        match self.load(id, View::Current)? {
            Node::Leaf { keys, values } => {
                for stored in &values {
                    tuple::decode(stored)?;
                }
                if keys.is_empty() && !is_root {
                    return Err(Error::Corrupt(format!(
                        "leaf {id} is empty but not the root"
                    )));
                }
                if !keys.windows(2).all(|w| w[0] < w[1]) {
                    return Err(Error::Corrupt(format!(
                        "leaf {id} keys are not strictly increasing"
                    )));
                }
                if !keys.iter().all(|k| within(k)) {
                    return Err(Error::Corrupt(format!(
                        "leaf {id} has a key outside its separator bounds"
                    )));
                }
                match *leaf_depth {
                    None => *leaf_depth = Some(depth),
                    Some(d) if d != depth => {
                        return Err(Error::Corrupt("leaves are at different depths".into()));
                    }
                    Some(_) => {}
                }
            }
            Node::Internal { seps, children } => {
                if children.len() != seps.len() + 1 {
                    return Err(Error::Corrupt(format!(
                        "internal {id} has {} children for {} separators",
                        children.len(),
                        seps.len()
                    )));
                }
                if !seps.windows(2).all(|w| w[0] < w[1]) || !seps.iter().all(|s| within(s)) {
                    return Err(Error::Corrupt(format!(
                        "internal {id} separators are out of order or bounds"
                    )));
                }
                for (i, child) in children.into_iter().enumerate() {
                    let child_lo = if i == 0 {
                        lo.clone()
                    } else {
                        Some(seps[i - 1].clone())
                    };
                    let child_hi = if i == seps.len() {
                        hi.clone()
                    } else {
                        Some(seps[i].clone())
                    };
                    self.check_node(
                        child,
                        child_lo,
                        child_hi,
                        depth + 1,
                        false,
                        seen,
                        leaf_depth,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Maps a refused lock to [`Error::Locked`]. Other I/O errors pass through.
fn lock_error(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::WouldBlock {
        Error::Locked
    } else {
        Error::Io(e)
    }
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

#[cfg(test)]
#[path = "btree_tests.rs"]
pub(crate) mod tests;
