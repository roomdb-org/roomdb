//! The B+tree: ordered key/value storage with versions, transactions, key locks
//! and logical undo.
//!
//! Each key's entry holds its newest version: a tuple header (writer, tombstone,
//! undo pointer) followed by the payload. Older versions are kept in the undo area
//! and reached through the undo pointers. A delete writes a tombstone version rather
//! than removing the entry, so the key's history stays readable.
//!
//! Concurrency: a write locks its key exclusively until commit or rollback. A write to a key
//! another transaction holds, or to a key that changed after this transaction began, fails
//! at once with [`Error::Conflict`]. Reads take no locks: they see the snapshot taken when the
//! transaction began. Serializability comes from tracking read-write dependencies between
//! transactions (see the `ssi` module), which refuses any transaction that would close a cycle.
//! Nothing blocks, so there is no waiting and no deadlock.
//!
//! Undo is logical: a key operation is undone by restoring the stored version that
//! it replaced (or removing the key if there was none), so a rollback never restores
//! raw bytes that another transaction may share.
//!
//! Limits: keys up to `page_size / 8` bytes and values up to `page_size / 4` bytes,
//! both stored inline. Overflow pages are not implemented.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use std::io;

use roomdb_common::{Error, LockMode, Result, Vfs, VfsFile};

use crate::coord::Coord;
use crate::engine::{Engine, FROZEN, undo_page_of};
use crate::node::{Node, split_internal, split_leaf};
use crate::pager::{PageId, check_page_size, corrupt};
use crate::ssi::Ssi;
use crate::tuple::{self, TupleHeader};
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
    /// Read-write dependencies between in-process transactions, for serializability.
    ssi: Ssi,
    /// This process's attachment to the coordination file shared by all processes.
    coord: Coord<V>,
}

impl<V: Vfs> fmt::Debug for BTree<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BTree")
            .field("page_size", &self.page_size())
            .finish_non_exhaustive()
    }
}

/// A child split that the parent must absorb.
struct Split {
    sep: Vec<u8>,
    right: PageId,
}

/// Outcome of a physical removal below some node.
struct Removal {
    found: bool,
    /// The node freed its own page because it became empty.
    empty: bool,
}

/// What a purge reclaimed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PurgeStats {
    /// Superseded versions that no snapshot can reach any more.
    pub versions_cut: usize,
    /// Keys whose newest version was a tombstone visible to everyone.
    pub keys_removed: usize,
    /// Undo pages that held no reachable record.
    pub undo_pages_freed: usize,
    /// Commit-status entries that no reachable version refers to any more.
    pub commits_forgotten: usize,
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

/// The error for a transaction that serializability ruled out.
fn serialization_failure(txn: TxnId) -> Error {
    Error::Conflict(format!(
        "serialization failure: transaction {txn} would close a dependency cycle"
    ))
}

/// Commit-status entries above which a checkpoint purges first, so the checkpoint record
/// stays small.
const COMMIT_TABLE_LIMIT: usize = 4096;

/// How long a reader may hold a snapshot before the writer expires it, unless the
/// database was created with another limit: ten minutes, in nanoseconds.
pub const DEFAULT_MAX_TRANSACTION_AGE_NANOS: u64 = 10 * 60 * 1_000_000_000;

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
        let size = check_page_size(page_size)?;
        if max_transaction_age_nanos == 0 {
            return Err(Error::BadTransactionAge);
        }
        let [data, wal, wal_b, ctl, lock] = companion_names(path);
        let mut lease = vfs.create(&lock)?;
        lease.lock(LockMode::Exclusive).map_err(lock_error)?;
        let data = vfs.create(&data)?;
        let wal_a = vfs.create(&wal)?;
        let wal_b = vfs.create(&wal_b)?;
        let ctl = vfs.create(&ctl)?;
        let coord = Coord::attach(vfs, path, max_transaction_age_nanos)?;
        vfs.sync_dir(parent_dir(path))?;
        let eng = Engine::create(
            data,
            [wal_a, wal_b],
            ctl,
            size,
            cache_pages,
            max_transaction_age_nanos,
        )?;
        coord.set_stable(eng.log_end());
        Ok(Self {
            eng,
            _lease: Some(lease),
            locks: BTreeMap::new(),
            held: BTreeMap::new(),
            read_only: BTreeSet::new(),
            started: BTreeMap::new(),
            expired: BTreeSet::new(),
            checkpointing: false,
            ssi: Ssi::default(),
            coord,
        })
    }

    /// Opens a database. If the last run ended with transactions still open, they
    /// are rolled back and a checkpoint is written before this returns.
    pub fn open(vfs: &V, path: &str, cache_pages: usize) -> Result<Self> {
        let [data, wal, wal_b, ctl, lock] = companion_names(path);
        // Take the lease before touching the data: recovery must never run beside another writer.
        let mut lease = vfs.open(&lock)?;
        lease.lock(LockMode::Exclusive).map_err(lock_error)?;
        let data = vfs.open(&data)?;
        let wal_a = vfs.open(&wal)?;
        let wal_b = vfs.open(&wal_b)?;
        let ctl = vfs.open(&ctl)?;
        let eng = Engine::open(data, [wal_a, wal_b], ctl, cache_pages)?;
        let coord = Coord::attach(vfs, path, eng.max_transaction_age())?;
        let mut tree = Self {
            eng,
            _lease: Some(lease),
            locks: BTreeMap::new(),
            held: BTreeMap::new(),
            read_only: BTreeSet::new(),
            started: BTreeMap::new(),
            expired: BTreeSet::new(),
            checkpointing: false,
            ssi: Ssi::default(),
            coord,
        };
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
        let wal_a = vfs.open(&wal)?;
        let wal_b = vfs.open(&wal_b)?;
        let ctl = vfs.open(&ctl)?;
        let coord = Coord::attach_reader(vfs, path)?;
        Ok(Self {
            eng: Engine::open_reader(data, [wal_a, wal_b], ctl, cache_pages)?,
            _lease: None,
            locks: BTreeMap::new(),
            held: BTreeMap::new(),
            read_only: BTreeSet::new(),
            started: BTreeMap::new(),
            expired: BTreeSet::new(),
            checkpointing: false,
            ssi: Ssi::default(),
            coord,
        })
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

    /// Starts a transaction and returns its id.
    pub fn begin(&mut self) -> Result<TxnId> {
        self.writable()?;
        self.expire_transactions()?;
        let txn = self.eng.begin()?;
        self.started.insert(txn, self.coord.now());
        self.ssi.begin(txn);
        Ok(txn)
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
        self.ssi.tracked_len()
    }

    /// Log position the next record takes. Tests compare it with the bytes copied.
    #[cfg(test)]
    pub(crate) fn log_end(&self) -> u64 {
        self.eng.log_end()
    }

    /// Starts a read-only snapshot transaction. Its reads see exactly the data
    /// committed before it began, and never wait for or conflict with writers.
    pub fn begin_snapshot(&mut self) -> Result<TxnId> {
        if self.is_read_only() {
            // One snapshot at a time: the pin is a single slot.
            if !self.read_only.is_empty() {
                return Err(Error::TransactionActive);
            }
            let at = self.coord.pin_snapshot();
            return match self.eng.begin_snapshot(at) {
                Ok(txn) => {
                    self.read_only.insert(txn);
                    Ok(txn)
                }
                Err(e) => {
                    self.coord.clear_snapshot();
                    Err(e)
                }
            };
        }
        self.expire_transactions()?;
        let txn = self.eng.begin()?;
        self.started.insert(txn, self.coord.now());
        self.ssi.begin(txn);
        self.read_only.insert(txn);
        self.publish_snapshots();
        Ok(txn)
    }

    /// Commits a transaction. Returns once its changes are durable. On a read-only
    /// handle, ends a snapshot instead.
    pub fn commit(&mut self, txn: TxnId) -> Result<()> {
        if self.is_read_only() {
            return self.end_reader_snapshot(txn);
        }
        self.expire_transactions()?;
        if self.expired.remove(&txn) {
            return Err(Error::TransactionTooOld);
        }
        // A pivot cannot commit: the dependency cycle it closes would not be serializable.
        if self.ssi.is_doomed(txn) || self.ssi.is_pivot(txn) {
            self.started.remove(&txn);
            self.rollback_writer(txn)?;
            return Err(serialization_failure(txn));
        }
        self.started.remove(&txn);
        self.eng.commit(txn)?;
        if let Some(lsn) = self.eng.commit_lsn(txn) {
            self.ssi.committed(txn, lsn);
        }
        self.read_only.remove(&txn);
        self.release(txn);
        self.end_operation()
    }

    /// Undoes a transaction's changes and ends it. On a read-only handle, ends a snapshot.
    pub fn rollback(&mut self, txn: TxnId) -> Result<()> {
        if self.is_read_only() {
            return self.end_reader_snapshot(txn);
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
        self.eng.reload_header()?;
        self.ssi.forget(txn);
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

    /// Ends a snapshot taken on a read-only handle and lets the writer move on.
    fn end_reader_snapshot(&mut self, txn: TxnId) -> Result<()> {
        if !self.read_only.remove(&txn) {
            return Err(Error::NoTransaction);
        }
        self.eng.end_snapshot(txn);
        self.coord.clear_snapshot();
        Ok(())
    }

    /// Called when a transaction ends: the log is at an operation boundary, so readers
    /// may take their snapshot here, and the oldest live snapshot is republished.
    fn end_operation(&mut self) -> Result<()> {
        self.coord.set_stable(self.eng.log_end());
        self.publish_snapshots();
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

    /// Publishes this process's oldest live snapshot to the coordination file, or
    /// clears its slot when none is open.
    fn publish_snapshots(&self) {
        match self.ssi.oldest_active() {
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
        // Between operations, so the log end is a consistent point for readers.
        let at = self.eng.log_end();
        self.coord.set_stable(at);
        if self.coord.read_horizon()? < at {
            return Ok(());
        }
        self.eng.checkpoint()
    }

    /// First LSN of the active log. Tests check that checkpoints truncate the log.
    #[cfg(test)]
    pub(crate) fn log_base(&self) -> u64 {
        self.eng.log_base()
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
        self.page_size() / 4
    }

    /// Returns the value stored under `key`, if any. Locks the key for `txn`.
    pub fn get(&mut self, txn: TxnId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.check_alive(txn)?;
        if self.read_only.contains(&txn) {
            return self.read_snapshot(txn, key);
        }
        if self.is_read_only() {
            // A read-only handle has no transactions of its own, only snapshots.
            return Err(Error::NoTransaction);
        }
        // Reads take no lock: they see the snapshot taken when the transaction began.
        self.check_serializable(txn)?;
        self.snapshot_get(txn, key)
    }

    /// Reads `key` in a snapshot. On a read-only handle the pin must hold before and
    /// after the read. If the writer expired it, the snapshot ends and the read fails,
    /// so a page the checkpoint overwrote is never returned.
    fn read_snapshot(&mut self, txn: TxnId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if !self.is_read_only() {
            self.check_serializable(txn)?;
            return self.snapshot_get(txn, key);
        }
        if !self.coord.pin_valid(txn) {
            return self.expire_snapshot(txn);
        }
        let value = self.snapshot_get(txn, key);
        if !self.coord.pin_valid(txn) {
            return self.expire_snapshot(txn);
        }
        value
    }

    /// Ends a snapshot whose pin the writer expired, so this handle can begin another.
    fn expire_snapshot(&mut self, txn: TxnId) -> Result<Option<Vec<u8>>> {
        self.end_reader_snapshot(txn)?;
        Err(Error::SnapshotTooOld)
    }

    /// The value of `key` as of the snapshot `reader` began with. Walks the versions
    /// from newest to oldest and returns the first one that is visible to it.
    fn snapshot_get(&mut self, reader: TxnId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.eng.last_of(reader)?;
        self.ssi.read(reader, key);
        // Versions the reader cannot see were written after it began: they are the
        // dependencies its read creates.
        let mut skipped = Vec::new();
        let mut value = None;
        if let Some(mut stored) = self.stored_of(key)? {
            loop {
                let (header, payload) = tuple::decode(&stored)?;
                if self.eng.visible_to(reader, header.writer) {
                    value = Some(if header.tombstone {
                        None
                    } else {
                        Some(payload.to_vec())
                    });
                    break;
                }
                skipped.push(header.writer);
                if header.undo == 0 {
                    break;
                }
                stored = self.eng.read_undo(header.undo)?;
            }
        }
        let pivots = self.ssi.overwritten(reader, &skipped);
        if self.ssi.resolve(reader, &pivots) {
            self.ssi.doom(reader);
            return Err(serialization_failure(reader));
        }
        Ok(value.flatten())
    }

    /// Fails if the serializability check doomed this transaction. It must roll back.
    fn check_serializable(&self, txn: TxnId) -> Result<()> {
        if self.ssi.is_doomed(txn) {
            Err(serialization_failure(txn))
        } else {
            Ok(())
        }
    }

    /// Snapshot isolation's rule: a write fails if the key's current version was written by a
    /// transaction this one cannot see, which means it changed after this one began.
    fn check_first_committer(&mut self, txn: TxnId, key: &[u8]) -> Result<()> {
        let Some(stored) = self.stored_of(key)? else {
            return Ok(());
        };
        let (header, _) = tuple::decode(&stored)?;
        if header.writer != txn && !self.eng.visible_to(txn, header.writer) {
            self.ssi.doom(txn);
            return Err(Error::Conflict(format!(
                "transaction {txn}: the key was written after it began"
            )));
        }
        Ok(())
    }

    /// Records a write for the serializability check. If it completes a pivot, the
    /// transaction is doomed.
    fn note_write(&mut self, txn: TxnId, key: &[u8]) -> Result<()> {
        let pivots = self.ssi.wrote(txn, key);
        if self.ssi.resolve(txn, &pivots) {
            self.ssi.doom(txn);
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
        self.check_serializable(txn)?;
        self.lock(txn, key)?;
        self.check_first_committer(txn, key)?;
        let old = self.stored_of(key)?;
        let start = self.eng.last_of(txn)?;
        if let Err(e) = self.write_version(txn, key, value, false, &old) {
            self.undo_to(txn, start)?;
            return Err(e);
        }
        self.eng.log_op(txn, key, old, start)?;
        self.note_write(txn, key)?;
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
        self.check_serializable(txn)?;
        self.ssi.read(txn, key);
        self.lock(txn, key)?;
        self.check_first_committer(txn, key)?;
        let old = self.stored_of(key)?;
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
        self.maybe_checkpoint()?;
        Ok(true)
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
        for id in self.eng.undo_pages()? {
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
        Ok(match self.stored_of(key)? {
            Some(stored) => Some(tuple::decode(&stored)?.0.writer),
            None => None,
        })
    }

    /// Every version of `key`, newest first, following undo pointers. Tests use it to
    /// check the version store.
    #[cfg(test)]
    pub(crate) fn version_chain(&mut self, key: &[u8]) -> Result<Vec<(TupleHeader, Vec<u8>)>> {
        let mut out = Vec::new();
        let Some(mut stored) = self.stored_of(key)? else {
            return Ok(out);
        };
        loop {
            let (header, payload) = tuple::decode(&stored)?;
            out.push((header, payload.to_vec()));
            if header.undo == 0 {
                return Ok(out);
            }
            stored = self.eng.read_undo(header.undo)?;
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
        self.expire_transactions()?;
        // Every running transaction may read an old version, snapshot or not.
        let readers: Vec<TxnId> = self.ssi.active();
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
        if let Some((&tail, older)) = pages.split_first() {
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
            bytes = self.eng.read_undo(header.undo)?;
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
        match self.load(id)? {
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
    fn undo_chain(&mut self, txn: TxnId, from: Lsn, stop: Lsn) -> Result<()> {
        let mut next = from;
        while next != stop && next != 0 {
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
        match old {
            Some(stored) => self.put_stored(txn, key, &stored),
            None => self.remove_physical(txn, key).map(|_| ()),
        }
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
        let header = TupleHeader {
            writer: txn,
            tombstone,
            undo,
        };
        let stored = tuple::encode(header, payload);
        self.put_stored(txn, key, &stored)
    }

    /// The stored entry (header and payload) for `key`, if the tree has one.
    fn stored_of(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut id = self.eng.header().root;
        loop {
            match self.load(id)? {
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

    fn load(&mut self, id: PageId) -> Result<Node> {
        Node::decode(&self.eng.read(id)?)
    }

    fn insert_at(
        &mut self,
        txn: TxnId,
        id: PageId,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<Split>> {
        match self.load(id)? {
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
        match self.load(id)? {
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
            match self.load(root)? {
                Node::Internal { children, .. } if children.len() == 1 => {
                    self.eng.free(txn, root)?;
                    self.eng.set_root(txn, children[0])?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn collect(&mut self, id: PageId, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        match self.load(id)? {
            Node::Leaf { keys, values } => {
                for (key, stored) in keys.into_iter().zip(values) {
                    let (header, payload) = tuple::decode(&stored)?;
                    if !header.tombstone {
                        out.push((key, payload.to_vec()));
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
        match self.load(id)? {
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
