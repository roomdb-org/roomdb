//! Storage engine: pages, the log and the control file, with several open
//! transactions, checkpoints, and the physical half of crash recovery.
//!
//! The protocol:
//!
//! * Each page change is logged before it is applied in memory, tagged with its
//!   transaction. The first change to a page after a checkpoint also logs the
//!   page's full image, so recovery can rebuild a page a torn write damaged.
//! * A key operation is logged as one logical `Op` record after its physical
//!   changes. Undoing an `Op` runs the inverse operation by key (see `btree`), so a
//!   rollback never restores raw bytes that another transaction may have shared.
//!   The physical changes of a completed operation are skipped during undo.
//! * Commit makes the log durable. Dirty pages reach the data file only at a
//!   checkpoint, after the records that describe them are durable (the WAL rule).
//! * A read-only engine rebuilds pages as of a snapshot from the data file and the
//!   logged changes, so it never needs the writer's cache.
//! * Recovery redoes physical changes from the last checkpoint. The B+tree then
//!   undoes every transaction that never committed.

use std::collections::{BTreeMap, BTreeSet};

use std::sync::Arc;

use roomdb_common::{Error, Result, VfsFile};

use crate::ctl::Ctl;
use crate::group_commit::GroupCommit;
pub(crate) use crate::header::Header;
pub(crate) use crate::limits::Limits;
use crate::node::Node;
pub(crate) use crate::open_snapshot::OpenSnapshot;
use crate::pager::{
    PAGE_HEADER_LEN, PageId, Pager, TYPE_FREE, check_page_size, corrupt, lsn_of, set_lsn, u32_at,
    u64_at,
};
pub(crate) use crate::read_state::ReadState;
use crate::wal::{Lsn, Record, TxnId, Wal};

const MAGIC: &[u8; 8] = b"ROOMDB01";
const FORMAT_VERSION: u32 = 5;
const CHECKSUM_CRC32C: u8 = 1;
const TYPE_HEADER: u8 = 0xF0;
/// Writer id of a version committed before every open and future snapshot. Purge
/// writes it in place of the real writer, so the commit table can forget that writer.
/// Transaction ids are log positions, which are never zero.
pub(crate) const FROZEN: TxnId = 0;
/// Page type of an undo page, which holds superseded tuple versions.
pub(crate) const TYPE_UNDO: u8 = 4;
/// Bytes at the start of an undo page before its records: type, then the previous undo page.
pub(crate) const UNDO_HEADER_LEN: usize = 24;
/// Undo pointers are `page * UNDO_PTR_SCALE + offset`. Offsets are below the page size, which is at most 64 KiB.
pub(crate) const UNDO_PTR_SCALE: u64 = 1 << 16;

#[cfg(test)]
thread_local! {
    static FAIL_AFTER_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AFTER_LOG_REFRESH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static LOG_READ_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Number of attempts at reading the log for a snapshot start on this thread, so far. Tests
/// take the difference across one start.
#[cfg(test)]
pub(crate) fn log_read_attempts() -> usize {
    LOG_READ_ATTEMPTS.with(|n| n.get())
}

/// Tests make the next snapshot run `hook` once: after the snapshot has refreshed its view of
/// the log, and before it reads the log. The hook stands for another process, which may
/// checkpoint the writer in that window.
#[cfg(test)]
pub(crate) fn after_next_log_refresh(hook: Box<dyn FnOnce()>) {
    AFTER_LOG_REFRESH.with(|h| *h.borrow_mut() = Some(hook));
}

/// The pages a read sees: the writer's current pages, or the pages as of an open snapshot. The
/// snapshot is named by its LSN, which is also the transaction id that stands for it. Reads take
/// the view as an argument, so two snapshots on one read-only engine never share state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Current,
    Snapshot(Lsn),
}

#[derive(Debug)]
pub(crate) struct Engine<F: VfsFile> {
    pager: Pager<F>,
    wal: Wal<F>,
    ctl: Ctl<F>,
    header: Header,
    /// Open transactions, each with its most recent record.
    txns: BTreeMap<TxnId, Lsn>,
    /// Committed transactions and the position their commit is visible from. Rebuilt from the log on open.
    commits: BTreeMap<TxnId, Lsn>,
    /// Transactions whose `Commit` record is appended but not yet published, with the record's
    /// LSN. Readers do not see them until [`Engine::finish_commit`]. A checkpoint lists them as
    /// committed: it syncs the log first, so their records are durable by then.
    committing: BTreeMap<TxnId, Lsn>,
    /// Pages whose full image is in the log since the last checkpoint.
    full_image_logged: BTreeSet<PageId>,
    /// Present only in a read-only engine: the log changes it reads pages through.
    reader: Option<ReadState>,
}

/// One change to a page, as the log recorded it.
#[derive(Debug)]
pub(crate) enum Change {
    /// A full page image, logged before the page's first change after a checkpoint.
    Image { lsn: Lsn, image: Vec<u8> },
    /// Bytes written at `offset` by the change logged at `lsn`.
    Bytes {
        lsn: Lsn,
        offset: u32,
        bytes: Vec<u8>,
    },
}

/// Reads of a page that fail their checksum are retried this many times. A checkpoint
/// writes each page in one go, so a retry sees either the old or the new bytes.
const READ_ATTEMPTS: usize = 1000;

/// Starting a snapshot is tried this many times when the log moves under it. A checkpoint
/// moves the log by one step, so a retry normally succeeds at once. The bound turns a writer
/// that keeps checkpointing into an error, not a loop.
const SNAPSHOT_ATTEMPTS: usize = 100;

impl<F: VfsFile> Engine<F> {
    /// Formats a new database into three empty files.
    pub(crate) fn create(
        data: F,
        wal_files: [F; 2],
        wal_syncs: [F; 2],
        ctl_file: F,
        page_size: usize,
        cache_pages: usize,
        limits: Limits,
    ) -> Result<Self> {
        let wal = Wal::create(wal_files, wal_syncs)?;
        let ctl = Ctl::create(ctl_file)?;
        let header = Header {
            page_size,
            root: 1,
            page_count: 2,
            free_head: 0,
            undo_tail: 0,
            undo_used: 0,
            max_transaction_age: limits.max_transaction_age,
            undo_pages: 0,
            undo_alert_bytes: limits.undo_alert_bytes,
            undo_purge_bytes: limits.undo_purge_bytes,
        };
        let durable = wal.durable();
        let mut engine = Self {
            pager: Pager::new(data, page_size, cache_pages, durable),
            wal,
            ctl,
            header,
            txns: BTreeMap::new(),
            commits: BTreeMap::new(),
            committing: BTreeMap::new(),
            full_image_logged: BTreeSet::new(),
            reader: None,
        };
        engine.pager.install(0, encode_header(&header), true)?;
        let leaf = Node::Leaf {
            keys: Vec::new(),
            values: Vec::new(),
        };
        engine.pager.install(1, leaf.encode(page_size), true)?;
        engine.pager.flush_all()?;
        engine.pager.sync_data()?;
        Ok(engine)
    }

    /// Opens a database and replays the log's physical changes. Transactions still
    /// open afterwards are listed by [`Engine::open_txns`] for the caller to undo.
    pub(crate) fn open(
        data: F,
        wal_files: [F; 2],
        wal_syncs: [F; 2],
        ctl_file: F,
        cache_pages: usize,
    ) -> Result<Self> {
        let (ctl, state) = Ctl::open(ctl_file)?;
        let (mut wal, records) = Wal::open(wal_files, wal_syncs, state.active)?;
        wal.truncate_to_end()?;
        let page_size = probe_page_size(&data)?;
        let durable = wal.durable();
        let mut engine = Self {
            pager: Pager::new(data, page_size, cache_pages, durable),
            wal,
            ctl,
            header: Header {
                page_size,
                root: 1,
                page_count: 2,
                free_head: 0,
                undo_tail: 0,
                undo_used: 0,
                max_transaction_age: 0,
                undo_pages: 0,
                undo_alert_bytes: 0,
                undo_purge_bytes: 0,
            },
            txns: BTreeMap::new(),
            commits: BTreeMap::new(),
            committing: BTreeMap::new(),
            full_image_logged: BTreeSet::new(),
            reader: None,
        };
        engine.recover(records, state.checkpoint)?;
        Ok(engine)
    }

    /// Opens a database read-only. Nothing is recovered or written. Pages are read from
    /// the data file and brought up to a snapshot from the log (see [`Engine::begin_snapshot`]).
    pub(crate) fn open_reader(
        data: F,
        wal_files: [F; 2],
        wal_syncs: [F; 2],
        ctl_file: F,
        cache_pages: usize,
    ) -> Result<Self> {
        let (ctl, state) = Ctl::open(ctl_file)?;
        let wal = Wal::open_reader(wal_files, wal_syncs, state.active)?;
        let page_size = probe_page_size(&data)?;
        let durable = wal.durable();
        let scanned = wal.base();
        let mut engine = Self {
            pager: Pager::new(data, page_size, cache_pages, durable),
            wal,
            ctl,
            header: Header {
                page_size,
                root: 1,
                page_count: 2,
                free_head: 0,
                undo_tail: 0,
                undo_used: 0,
                max_transaction_age: 0,
                undo_pages: 0,
                undo_alert_bytes: 0,
                undo_purge_bytes: 0,
            },
            txns: BTreeMap::new(),
            commits: BTreeMap::new(),
            committing: BTreeMap::new(),
            full_image_logged: BTreeSet::new(),
            reader: Some(ReadState {
                changes: BTreeMap::new(),
                scanned,
                snapshots: BTreeMap::new(),
            }),
        };
        engine.seed_checkpoint(state.checkpoint)?;
        Ok(engine)
    }

    /// The commit table that the checkpoint at `lsn` of log file `index` carries. A reader
    /// starts from the first record of the active log, which may be well after older commits,
    /// so the checkpoint carries their status. Lsn 0 is the state before any checkpoint.
    fn checkpoint_commits(&self, index: usize, lsn: Lsn) -> Result<BTreeMap<TxnId, Lsn>> {
        if lsn == 0 {
            return Ok(BTreeMap::new());
        }
        match self.wal.record_in(index, lsn)? {
            Record::Checkpoint { commits, .. } => Ok(commits.into_iter().collect()),
            _ => Err(corrupt(
                "control file points at a record that is not a checkpoint",
            )),
        }
    }

    /// Seeds the commit table from the checkpoint at `lsn` of the active log.
    fn seed_checkpoint(&mut self, lsn: Lsn) -> Result<()> {
        let commits = self.checkpoint_commits(self.wal.active(), lsn)?;
        self.commits.extend(commits);
        Ok(())
    }

    /// Follows the control file. If a checkpoint has switched the active log, a reader
    /// starts over on the new log and reseeds the commit table from its checkpoint. The
    /// commit table is read before anything changes, so a failed read leaves the view as it was.
    fn refresh_log(&mut self) -> Result<()> {
        let state = self.ctl.current()?;
        // The file index alone can repeat: two copies between a reader's snapshots bring the
        // log back to the same file, with a new base. Each copy moves the base strictly
        // forward, so a changed base always means the log moved.
        if state.active == self.wal.active() && self.wal.base_of(state.active)? == self.wal.base() {
            return Ok(());
        }
        let commits = self.checkpoint_commits(state.active, state.checkpoint)?;
        self.wal.switch_reader(state.active)?;
        let reader = self.reader.as_mut().ok_or(Error::ReadOnlyDatabase)?;
        reader.changes.clear();
        reader.scanned = self.wal.base();
        self.commits = commits;
        Ok(())
    }

    /// Reads the log records a snapshot at `at` needs, from the reader's view of the log. A
    /// checkpoint of another process can move the log during the read. It copies the log to
    /// the other file, and a later checkpoint can copy it back over the file being read, with
    /// a new base. The control file shows when that happened. Its checkpoint changes at every
    /// checkpoint, and a file is rewritten only while the control file names the other one. So
    /// when the control file names the same checkpoint before the read and after it, no copy
    /// overlapped the read, and the records are whole. Otherwise the read is discarded and the
    /// view is taken again. An error is returned as it is when nothing moved: then nothing was
    /// rewritten under the read, so the error is real.
    fn read_log_records(&mut self, at: Lsn) -> Result<Vec<(Lsn, Record)>> {
        for _ in 0..SNAPSHOT_ATTEMPTS {
            #[cfg(test)]
            LOG_READ_ATTEMPTS.with(|n| n.set(n.get() + 1));
            let before = self.ctl.current()?;
            let read = self.refresh_and_read(at);
            if self.ctl.current()? == before {
                return read;
            }
        }
        Err(Error::Conflict(
            "the log moved during a snapshot; retry".into(),
        ))
    }

    /// One attempt at [`Engine::read_log_records`]: refreshes the view of the log, then reads
    /// the records from the reader's position up to `at`.
    fn refresh_and_read(&mut self, at: Lsn) -> Result<Vec<(Lsn, Record)>> {
        self.refresh_log()?;
        #[cfg(test)]
        if let Some(hook) = AFTER_LOG_REFRESH.with(|h| h.borrow_mut().take()) {
            hook();
        }
        let scanned = self.reader.as_ref().ok_or(Error::ReadOnlyDatabase)?.scanned;
        if at > scanned {
            self.wal.read_range(scanned, at)
        } else {
            Ok(Vec::new())
        }
    }

    /// Whether this engine is read-only.
    pub(crate) fn is_reader(&self) -> bool {
        self.reader.is_some()
    }

    /// Opens a snapshot at log position `at`, or adds a holder to one already open there.
    /// Brings the commit table and the page changes up to `at`, and loads the header as of
    /// `at` the first time. Returns the transaction id that stands for the snapshot, which is
    /// `at` itself.
    pub(crate) fn begin_snapshot(&mut self, at: Lsn) -> Result<TxnId> {
        let records = self.read_log_records(at)?;
        let state = self.reader.as_mut().ok_or(Error::ReadOnlyDatabase)?;
        for (lsn, record) in records {
            match record {
                Record::Commit { txn, .. } => {
                    self.commits.insert(txn, lsn);
                }
                Record::FullPage { page, image } => {
                    state
                        .changes
                        .entry(page)
                        .or_default()
                        .push(Change::Image { lsn, image });
                }
                Record::Update {
                    page,
                    offset,
                    after,
                    ..
                }
                | Record::Clr {
                    page,
                    offset,
                    bytes: after,
                    ..
                } => {
                    state.changes.entry(page).or_default().push(Change::Bytes {
                        lsn,
                        offset,
                        bytes: after,
                    });
                }
                _ => {}
            }
        }
        state.scanned = state.scanned.max(at);
        if !self.reader_mut()?.snapshots.contains_key(&at) {
            // The header as of `at` is the page 0 that `at` sees.
            let header = decode_header(&self.read_as_of(0, at)?)?;
            self.reader_mut()?
                .snapshots
                .insert(at, OpenSnapshot { holders: 0, header });
            // `header()` keeps reporting the newest header loaded, as it did before snapshots
            // took their own. Reads that need a snapshot's header use `header_at`.
            self.header = header;
        }
        let open = self
            .reader_mut()?
            .snapshots
            .get_mut(&at)
            .ok_or(Error::NoTransaction)?;
        open.holders += 1;
        self.txns.insert(at, at);
        Ok(at)
    }

    /// The header a view sees: the writer's current header, or the header of an open snapshot.
    pub(crate) fn header_at(&self, view: View) -> Result<Header> {
        match view {
            View::Current => Ok(self.header),
            View::Snapshot(at) => Ok(self
                .reader
                .as_ref()
                .ok_or(Error::ReadOnlyDatabase)?
                .snapshots
                .get(&at)
                .ok_or(Error::NoTransaction)?
                .header),
        }
    }

    /// The header of the newest open snapshot on a read-only engine, or `None` if none is open.
    pub(crate) fn newest_snapshot_header(&self) -> Option<Header> {
        self.reader
            .as_ref()?
            .snapshots
            .last_key_value()
            .map(|(_, open)| open.header)
    }

    /// Releases one holder of the snapshot `at`. Returns true when that was the last holder,
    /// so the snapshot is closed and its LSN is no longer open.
    pub(crate) fn end_snapshot(&mut self, at: Lsn) -> bool {
        let Some(state) = self.reader.as_mut() else {
            return false;
        };
        let Some(open) = state.snapshots.get_mut(&at) else {
            return false;
        };
        open.holders -= 1;
        if open.holders > 0 {
            return false;
        }
        state.snapshots.remove(&at);
        self.txns.remove(&at);
        true
    }

    /// Closes every open snapshot at once, which the writer's expiry of the shared pin
    /// requires. Returns each LSN with its holder count, so the handle can track the holders.
    pub(crate) fn drop_snapshots(&mut self) -> Vec<(Lsn, usize)> {
        let Some(state) = self.reader.as_mut() else {
            return Vec::new();
        };
        let dropped: Vec<(Lsn, usize)> = std::mem::take(&mut state.snapshots)
            .into_iter()
            .map(|(at, open)| (at, open.holders))
            .collect();
        for (at, _) in &dropped {
            self.txns.remove(at);
        }
        dropped
    }

    /// The read-only state, or an error on a writer.
    fn reader_mut(&mut self) -> Result<&mut ReadState> {
        self.reader.as_mut().ok_or(Error::ReadOnlyDatabase)
    }

    /// Whether the dirty pages have grown past the point where a checkpoint is due.
    pub(crate) fn checkpoint_due(&self) -> bool {
        self.pager.dirty_count() > 4 * self.pager.capacity()
    }

    pub(crate) fn header(&self) -> Header {
        self.header
    }

    /// The transaction age limit recorded in the header, in nanoseconds.
    pub(crate) fn max_transaction_age(&self) -> u64 {
        self.header.max_transaction_age
    }

    /// Whether `writer`'s changes are part of a snapshot taken by `reader`. A
    /// snapshot is the reader's begin position, so a version is visible when its
    /// writer committed before that point (or is the reader itself).
    pub(crate) fn visible_to(&self, reader: TxnId, writer: TxnId) -> bool {
        writer == reader || self.committed_before(writer, reader)
    }

    /// Whether `writer` committed at a log position before `lsn`.
    pub(crate) fn committed_before(&self, writer: TxnId, lsn: Lsn) -> bool {
        writer == FROZEN || self.commits.get(&writer).is_some_and(|&c| c < lsn)
    }

    /// Drops commit-status entries that no reachable version refers to any more.
    pub(crate) fn forget_commits(&mut self, referenced: &BTreeSet<TxnId>) {
        self.commits.retain(|writer, _| referenced.contains(writer));
    }

    /// Number of commit-status entries held.
    pub(crate) fn commit_table_len(&self) -> usize {
        self.commits.len()
    }

    /// Tests make the next checkpoint fail after it copies the log, before the control
    /// file names the copy.
    #[cfg(test)]
    pub(crate) fn fail_next_checkpoint_after_copy() {
        FAIL_AFTER_COPY.with(|f| f.set(true));
    }

    /// First LSN of the active log file. Tests check that checkpoints move it.
    #[cfg(test)]
    pub(crate) fn log_base(&self) -> Lsn {
        self.wal.base()
    }

    /// The log position the next record will take. Used as the purge horizon when no snapshot is open.
    pub(crate) fn log_end(&self) -> Lsn {
        self.wal.end()
    }

    /// Replaces a superseded version in place. The new bytes must be the same length.
    pub(crate) fn rewrite_undo(&mut self, txn: TxnId, ptr: u64, bytes: &[u8]) -> Result<()> {
        self.last_of(txn)?;
        let page = ptr / UNDO_PTR_SCALE;
        let at = (ptr % UNDO_PTR_SCALE) as usize;
        let mut image = self.pager.read(page)?;
        if image[0] != TYPE_UNDO || at + 4 > image.len() {
            return Err(corrupt(format!(
                "undo pointer {ptr} does not name a record"
            )));
        }
        let len = u32_at(&image, at) as usize;
        if len != bytes.len() || at + 4 + len > image.len() {
            return Err(corrupt("undo record rewrite must keep its length"));
        }
        image[at + 4..at + 4 + len].copy_from_slice(bytes);
        self.write(txn, page, image)
    }

    /// Sets the link from an undo page to the older undo page before it.
    pub(crate) fn set_undo_prev(&mut self, txn: TxnId, page: PageId, prev: PageId) -> Result<()> {
        let mut image = self.pager.read(page)?;
        if image[0] != TYPE_UNDO {
            return Err(corrupt(format!("page {page} is not an undo page")));
        }
        image[16..24].copy_from_slice(&prev.to_le_bytes());
        self.write(txn, page, image)
    }

    /// Reads page `id` as `view` sees it. The writer's view is its current pages. A snapshot's view
    /// is the page as it was at the snapshot's LSN, rebuilt for a read-only engine. Fails with
    /// `NoTransaction` for a snapshot that is not open. The current view is not available on a
    /// read-only engine, whose pages are only ever read through snapshots.
    pub(crate) fn read(&self, id: PageId, view: View) -> Result<Vec<u8>> {
        match view {
            View::Current => {
                if self.reader.is_some() {
                    return Err(Error::ReadOnlyDatabase);
                }
                self.pager.read(id)
            }
            View::Snapshot(at) => {
                let state = self.reader.as_ref().ok_or(Error::ReadOnlyDatabase)?;
                if !state.snapshots.contains_key(&at) {
                    return Err(Error::NoTransaction);
                }
                self.read_as_of(id, at)
            }
        }
    }

    /// Rebuilds a page as of the snapshot at `at`. The data file's copy has some LSN, and every
    /// logged change to the page after that LSN and before the snapshot is applied in
    /// order. A change is applied only if its LSN is newer than the page's, the same
    /// rule recovery uses. A copy newer than the snapshot cannot be rebuilt, because
    /// the checkpoint that wrote it was gated on this reader.
    fn read_as_of(&self, id: PageId, at: Lsn) -> Result<Vec<u8>> {
        let mut base = None;
        for _ in 0..READ_ATTEMPTS {
            if let Some(image) = self.pager.read_stable(id)? {
                base = Some(image);
                break;
            }
        }
        // A copy with a bad checksum is torn. It is rebuilt from zeros, and the first logged full
        // image replaces the zeros, as recovery does. Without such an image the page is lost.
        let torn = base.is_none();
        let mut image = base.unwrap_or_else(|| vec![0u8; self.pager.page_size()]);
        let mut repaired = !torn;
        let state = self.reader.as_ref().ok_or(Error::ReadOnlyDatabase)?;
        let snapshot = at;
        let mut current = lsn_of(&image);
        if current >= snapshot {
            return Err(corrupt(format!(
                "page {id} is at LSN {current}, past the snapshot at {snapshot}"
            )));
        }
        if let Some(changes) = state.changes.get(&id) {
            for change in changes {
                match change {
                    Change::Image { lsn, image: full } => {
                        if *lsn >= snapshot {
                            break;
                        }
                        if *lsn > current {
                            image = full.clone();
                            set_lsn(&mut image, *lsn);
                            current = *lsn;
                            repaired = true;
                        }
                    }
                    Change::Bytes { lsn, offset, bytes } => {
                        if *lsn >= snapshot {
                            break;
                        }
                        if *lsn > current {
                            let start = *offset as usize;
                            let end = start + bytes.len();
                            if end > image.len() {
                                return Err(corrupt(format!(
                                    "logged change at LSN {lsn} runs past page {id}"
                                )));
                            }
                            image[start..end].copy_from_slice(bytes);
                            set_lsn(&mut image, *lsn);
                            current = *lsn;
                        }
                    }
                }
            }
        }
        if !repaired {
            return Err(corrupt(format!(
                "page {id} is damaged and the log has no full image of it before the snapshot"
            )));
        }
        Ok(image)
    }

    /// Transactions still open, with their most recent records. Used after recovery.
    pub(crate) fn open_txns(&self) -> Vec<(TxnId, Lsn)> {
        self.txns.iter().map(|(&t, &l)| (t, l)).collect()
    }

    /// The most recent record of an open transaction.
    pub(crate) fn last_of(&self, txn: TxnId) -> Result<Lsn> {
        self.txns.get(&txn).copied().ok_or(Error::NoTransaction)
    }

    /// Starts a transaction. Its id is the LSN of its `Begin` record.
    pub(crate) fn begin(&mut self) -> Result<TxnId> {
        let id = self.wal.end();
        self.wal.append(&Record::Begin { txn: id })?;
        self.txns.insert(id, id);
        Ok(id)
    }

    /// Commits a transaction and syncs the log before it returns, with the caller holding the
    /// engine. The engine's own transactions (purge, trimming) commit this way.
    pub(crate) fn commit(&mut self, txn: TxnId) -> Result<()> {
        self.commit_append(txn)?;
        self.wal.flush()?;
        self.finish_commit(txn)?;
        self.pager.set_durable(self.wal.durable());
        self.pager.trim()
    }

    /// Appends a transaction's `Commit` record and takes the transaction out of the open set. The
    /// record is not yet durable, and the commit is not published: readers do not see it until
    /// [`Engine::finish_commit`]. The caller waits on [`Engine::commit_group`] for the record
    /// first.
    /// Returns the LSN just past the record, which is the point the wait must reach.
    pub(crate) fn commit_append(&mut self, txn: TxnId) -> Result<Lsn> {
        let last = self.last_of(txn)?;
        let commit_lsn = self.wal.append(&Record::Commit { txn, prev: last })?;
        self.txns.remove(&txn);
        self.committing.insert(txn, commit_lsn);
        Ok(self.wal.end())
    }

    /// Publishes a commit whose record is durable. A reader at log position `S` sees a commit
    /// stored at `c` when `c < S`. Readers that began before this call have `S` before the current
    /// end, so they keep their view. Readers that begin from now on have `S` at or past the end.
    /// The commit is stored at the last byte before the end. No record starts there, so that value
    /// is below every later position and above every earlier one.
    pub(crate) fn finish_commit(&mut self, txn: TxnId) -> Result<()> {
        if self.committing.remove(&txn).is_none() {
            return Err(Error::NoTransaction);
        }
        self.commits.insert(txn, self.wal.end() - 1);
        Ok(())
    }

    /// Ends a commit whose record never became durable. Nothing is logged. A later record for the
    /// transaction would make recovery read it as committed, so the record simply stays unsynced.
    pub(crate) fn abandon_commit(&mut self, txn: TxnId) {
        self.committing.remove(&txn);
    }

    /// Fails if an earlier log sync failed. A commit checks this before it appends.
    pub(crate) fn check_log(&self) -> Result<()> {
        self.wal.group().check()
    }

    /// The group that shares log syncs. See [`GroupCommit`].
    pub(crate) fn commit_group(&self) -> Arc<GroupCommit<F>> {
        self.wal.group()
    }

    /// Records below this LSN are durable.
    pub(crate) fn durable(&self) -> Lsn {
        self.wal.durable()
    }

    /// Drops clean pages the cache no longer needs. Called once a commit is durable.
    pub(crate) fn trim_pages(&mut self) -> Result<()> {
        self.pager.trim()
    }

    /// Ends a transaction after its undo has been logged.
    pub(crate) fn abort(&mut self, txn: TxnId) -> Result<()> {
        let last = self.last_of(txn)?;
        self.wal.append(&Record::Abort { txn, prev: last })?;
        self.txns.remove(&txn);
        self.pager.trim()
    }

    /// Makes every appended record durable, if any is not yet. A rollback appends without
    /// syncing, so the stable LSN must wait for this before it is published.
    pub(crate) fn sync_log(&mut self) -> Result<()> {
        if self.wal.durable() < self.wal.end() {
            self.wal.flush()?;
            self.pager.set_durable(self.wal.durable());
        }
        Ok(())
    }

    /// Writes a checkpoint: flushes dirty pages, then records where recovery may start.
    /// Open transactions are recorded too, so recovery can undo them if they never commit.
    pub(crate) fn checkpoint(&mut self) -> Result<()> {
        self.wal.flush()?;
        self.pager.set_durable(self.wal.durable());
        self.pager.flush_all()?;
        self.pager.sync_data()?;

        let active: Vec<(TxnId, Lsn)> = self.open_txns();
        // Commits still waiting for their sync are listed as committed too. The sync at the top of
        // this function made their records durable, so recovery must treat them as committed.
        let commits: Vec<(TxnId, Lsn)> = self
            .commits
            .iter()
            .chain(self.committing.iter())
            .map(|(&t, &l)| (t, l))
            .collect();
        let lsn = self.wal.append(&Record::Checkpoint {
            active: active.clone(),
            commits,
        })?;
        self.wal.flush()?;
        self.pager.set_durable(self.wal.durable());

        // Records before the cut are never read again: recovery needs the checkpoint
        // and the open transactions' undo chains, and readers start from the checkpoint.
        // Copying the tail costs its length, so copy only when the span cut away is at
        // least as long as the tail. Then copying never costs more than was written.
        let cut = active.iter().map(|&(txn, _)| txn).fold(lsn, Lsn::min);
        let reclaimed = cut.saturating_sub(self.wal.base());
        let tail = self.wal.end() - cut;
        if reclaimed > 0 && reclaimed >= tail {
            let target = self.wal.copy_tail_to_inactive(cut)?;
            #[cfg(test)]
            if FAIL_AFTER_COPY.with(|f| f.replace(false)) {
                return Err(Error::Io(std::io::Error::other(
                    "injected failure after the log copy",
                )));
            }
            self.ctl.write(crate::state::State {
                checkpoint: lsn,
                active: target,
            })?;
            self.wal.activate(target, cut);
        } else {
            self.ctl.write(crate::state::State {
                checkpoint: lsn,
                active: self.wal.active(),
            })?;
        }
        self.full_image_logged.clear();
        self.reclaim_tail()
    }

    /// Gives trailing free pages back to the file, then cuts the file to the header's page
    /// count. Runs at the end of a checkpoint, which only happens once the reader gate has
    /// passed, and only with no transaction open in this process. Pages at the end of the file
    /// that are on the free list are unlinked and logged as one transaction. The file is cut
    /// only after that transaction's commit is durable in the log.
    ///
    /// The cut also returns pages that a vacuum moved away (see `vacuum.rs`). Those pages are
    /// past the header's page count after the vacuum commit, and the flush above has written the
    /// vacuum's changes, so they are clean when the cut runs.
    ///
    /// Why readers in other processes are safe. The gate means every open snapshot `S` is at
    /// or past this checkpoint `C`. A removed page was on the free list at `C`, and the flush
    /// above wrote that state to the data file, so each removed page is clean. No tree state at
    /// `S >= C` reaches a page that was free at `C`, unless a later transaction allocated it
    /// again. That allocation is followed by a write, and the first write after `C` logs the
    /// page's full image (`full_image_logged` was cleared above). A reader rebuilds the page
    /// from that image, so it never depends on bytes the cut removes. A page past the end of
    /// the data file reads as zeros with LSN 0, and the logged image replaces them. A page still
    /// referenced at `S` was written before `S`, so its image is in the log at an LSN at or
    /// below `S`. The gate is what lets the flush write the free state. `Pager::truncate`
    /// refuses a dirty page, so a trim without that flush cannot cut the file. The trim stops at
    /// the first page that is not on the free list, so undo pages and the tree are never removed.
    ///
    /// Crash window. Before the commit is durable, a crash undoes the trim transaction and
    /// the file keeps its length. After the commit is durable, recovery redoes the header
    /// and the free list from the log. The file may then be longer than the header claims,
    /// which is allowed, but it is never shorter, because the cut comes after the commit.
    /// Page 0 is not rewritten by the trim, so its copy in the data file stays stale until
    /// the next checkpoint flushes it. Recovery and readers both read it through the log.
    ///
    /// Cost. Finding the free pages at the end of the file means walking the whole free
    /// list, so each checkpoint with no open transaction costs O(free pages).
    fn reclaim_tail(&mut self) -> Result<()> {
        if !self.txns.is_empty() {
            return Ok(());
        }
        if self.header.page_count > 2 && self.header.free_head != 0 {
            self.unlink_free_tail()?;
        }
        self.pager.shrink_to(self.header.page_count)
    }

    /// Unlinks the free pages at the end of the file from the free list, in one logged
    /// transaction. Leaves the file length alone: `reclaim_tail` cuts it after the commit.
    fn unlink_free_tail(&mut self) -> Result<()> {
        let links = self.free_links()?;
        let free: BTreeMap<PageId, PageId> = links.iter().copied().collect();
        let mut count = self.header.page_count;
        while count > 2 && free.contains_key(&(count - 1)) {
            count -= 1;
        }
        if count == self.header.page_count {
            return Ok(());
        }
        // Every page from `count` up is free, so the list entries at or past `count` are exactly
        // the removed pages. The others keep their order, and each one's next pointer is
        // rewritten only when the old pointer named a removed page.
        let kept: Vec<PageId> = links
            .iter()
            .map(|&(id, _)| id)
            .filter(|&id| id < count)
            .collect();
        let txn = self.begin()?;
        for (pos, &id) in kept.iter().enumerate() {
            let want = kept.get(pos + 1).copied().unwrap_or(0);
            if free[&id] != want {
                let mut image = self.pager.read(id)?;
                image[PAGE_HEADER_LEN..PAGE_HEADER_LEN + 8].copy_from_slice(&want.to_le_bytes());
                self.write(txn, id, image)?;
            }
        }
        self.header.free_head = kept.first().copied().unwrap_or(0);
        self.header.page_count = count;
        self.write_header(txn)?;
        self.commit(txn)
    }

    /// Sets the header fields that a vacuum rewrites: the tree root, the undo tail, the head
    /// of the free list and the page count. Logged like any other header change.
    pub(crate) fn set_layout(
        &mut self,
        txn: TxnId,
        root: PageId,
        undo_tail: PageId,
        free_head: PageId,
        page_count: u64,
    ) -> Result<()> {
        self.header.root = root;
        self.header.undo_tail = undo_tail;
        self.header.free_head = free_head;
        self.header.page_count = page_count;
        self.write_header(txn)
    }

    /// Changes a page for transaction `txn`. Logs the change before applying it.
    pub(crate) fn write(&mut self, txn: TxnId, id: PageId, new: Vec<u8>) -> Result<()> {
        let last = self.last_of(txn)?;
        let mut old = self.pager.read(id)?;
        let mut new = new;
        // The checksum and LSN belong to the storage layer, not the node code.
        new[4..16].copy_from_slice(&old[4..16]);
        let Some((start, end)) = changed_range(&old, &new) else {
            return Ok(());
        };
        self.ensure_full_image(id, &old)?;
        let lsn = self.wal.append(&Record::Update {
            txn,
            prev: last,
            page: id,
            offset: start as u32,
            before: old[start..end].to_vec(),
            after: new[start..end].to_vec(),
        })?;
        self.txns.insert(txn, lsn);
        old[start..end].copy_from_slice(&new[start..end]);
        set_lsn(&mut old, lsn);
        self.pager.install(id, old, true)
    }

    /// Logs the logical record of a completed key operation. `start` is the
    /// transaction's last record before the operation began.
    pub(crate) fn log_op(
        &mut self,
        txn: TxnId,
        key: &[u8],
        old: Option<Vec<u8>>,
        start: Lsn,
    ) -> Result<()> {
        let lsn = self.wal.append(&Record::Op {
            txn,
            prev: start,
            key: key.to_vec(),
            old,
        })?;
        self.txns.insert(txn, lsn);
        Ok(())
    }

    /// Logs that an undo of an `Op` is finished. Undo continues at `undo_next`.
    pub(crate) fn log_compensate(&mut self, txn: TxnId, undo_next: Lsn) -> Result<()> {
        let last = self.last_of(txn)?;
        let lsn = self.wal.append(&Record::Compensate {
            txn,
            prev: last,
            undo_next,
        })?;
        self.txns.insert(txn, lsn);
        Ok(())
    }

    /// Reads a log record back.
    pub(crate) fn read_record(&mut self, lsn: Lsn) -> Result<Record> {
        self.wal.read(lsn)
    }

    /// Restores bytes of a page as the undo of an `Update`, logging a compensation
    /// record. `undo_next` is the record before that `Update`.
    pub(crate) fn undo_physical(
        &mut self,
        txn: TxnId,
        page: PageId,
        offset: u32,
        before: &[u8],
        undo_next: Lsn,
    ) -> Result<()> {
        let last = self.last_of(txn)?;
        let mut image = self.pager.read(page)?;
        self.ensure_full_image(page, &image)?;
        let lsn = self.wal.append(&Record::Clr {
            txn,
            prev: last,
            page,
            offset,
            bytes: before.to_vec(),
            undo_next,
        })?;
        self.txns.insert(txn, lsn);
        let start = offset as usize;
        image[start..start + before.len()].copy_from_slice(before);
        set_lsn(&mut image, lsn);
        self.pager.install(page, image, true)?;
        if page == 0 {
            // The in-memory header must follow the restored page, or later
            // allocations would use the undone free-list head.
            self.reload_header()?;
        }
        Ok(())
    }

    /// Returns a page id for new contents, reusing a freed page if one exists.
    pub(crate) fn allocate(&mut self, txn: TxnId) -> Result<PageId> {
        self.last_of(txn)?;
        let id = if self.header.free_head != 0 {
            let id = self.header.free_head;
            let image = self.pager.read(id)?;
            if image[0] != TYPE_FREE {
                return Err(corrupt(format!("free list points at live page {id}")));
            }
            self.header.free_head = u64_at(&image, PAGE_HEADER_LEN);
            id
        } else {
            let id = self.header.page_count;
            self.header.page_count += 1;
            self.pager
                .install(id, vec![0u8; self.header.page_size], true)?;
            id
        };
        self.write_header(txn)?;
        Ok(id)
    }

    /// Puts a page on the free list.
    pub(crate) fn free(&mut self, txn: TxnId, id: PageId) -> Result<()> {
        let mut image = vec![0u8; self.header.page_size];
        image[0] = TYPE_FREE;
        image[PAGE_HEADER_LEN..PAGE_HEADER_LEN + 8]
            .copy_from_slice(&self.header.free_head.to_le_bytes());
        self.write(txn, id, image)?;
        self.header.free_head = id;
        self.write_header(txn)
    }

    pub(crate) fn set_root(&mut self, txn: TxnId, root: PageId) -> Result<()> {
        self.header.root = root;
        self.write_header(txn)
    }

    /// Re-reads the header from page 0. Needed after an undo, which can change it.
    pub(crate) fn reload_header(&mut self) -> Result<()> {
        self.header = decode_header(&self.read(0, View::Current)?)?;
        Ok(())
    }

    /// Page ids on the free list, in list order. Used by consistency checks.
    pub(crate) fn free_list(&mut self) -> Result<Vec<PageId>> {
        Ok(self.free_links()?.into_iter().map(|(id, _)| id).collect())
    }

    /// The free list as `(page, next)` pairs, in list order.
    fn free_links(&mut self) -> Result<Vec<(PageId, PageId)>> {
        let mut links = Vec::new();
        let mut id = self.header.free_head;
        while id != 0 {
            if links.len() as u64 > self.header.page_count {
                return Err(corrupt("free list is longer than the file"));
            }
            let image = self.pager.read(id)?;
            if image[0] != TYPE_FREE {
                return Err(corrupt(format!("free list contains live page {id}")));
            }
            let next = u64_at(&image, PAGE_HEADER_LEN);
            links.push((id, next));
            id = next;
        }
        Ok(links)
    }

    /// Stores a superseded tuple version in the undo area and returns its pointer.
    /// Records are appended to the tail undo page; a new page is allocated when the
    /// tail is full. Every page change is logged like any other.
    pub(crate) fn append_undo(&mut self, txn: TxnId, bytes: &[u8]) -> Result<u64> {
        self.last_of(txn)?;
        let page_size = self.header.page_size;
        let need = 4 + bytes.len();
        if need > page_size - UNDO_HEADER_LEN {
            return Err(corrupt("superseded version does not fit an undo page"));
        }
        let used = self.header.undo_used as usize;
        if self.header.undo_tail == 0 || UNDO_HEADER_LEN + used + need > page_size {
            let id = self.allocate(txn)?;
            let mut image = vec![0u8; page_size];
            image[0] = TYPE_UNDO;
            image[16..24].copy_from_slice(&self.header.undo_tail.to_le_bytes());
            self.write(txn, id, image)?;
            self.header.undo_tail = id;
            self.header.undo_used = 0;
            self.header.undo_pages += 1;
            self.write_header(txn)?;
        }
        let page = self.header.undo_tail;
        let at = UNDO_HEADER_LEN + self.header.undo_used as usize;
        let mut image = self.pager.read(page)?;
        image[at..at + 4].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        image[at + 4..at + need].copy_from_slice(bytes);
        self.write(txn, page, image)?;
        self.header.undo_used += need as u32;
        self.write_header(txn)?;
        Ok(page * UNDO_PTR_SCALE + at as u64)
    }

    /// Records how many undo pages the chain holds now. Purge calls it after it relinks and frees pages.
    pub(crate) fn set_undo_page_count(&mut self, txn: TxnId, pages: u64) -> Result<()> {
        self.header.undo_pages = pages;
        self.write_header(txn)
    }

    /// Empties the undo chain after purge has freed every page in it. The next append starts a
    /// new page, since there is no tail to append to.
    pub(crate) fn clear_undo_chain(&mut self, txn: TxnId) -> Result<()> {
        self.header.undo_tail = 0;
        self.header.undo_used = 0;
        self.header.undo_pages = 0;
        self.write_header(txn)
    }

    /// Every undo page, tail first, following the chain. Consistency checks use it.
    pub(crate) fn undo_pages(&mut self) -> Result<Vec<PageId>> {
        let mut ids = Vec::new();
        let mut id = self.header.undo_tail;
        while id != 0 {
            if ids.len() as u64 > self.header.page_count {
                return Err(corrupt("undo chain is longer than the file"));
            }
            let image = self.pager.read(id)?;
            if image[0] != TYPE_UNDO {
                return Err(corrupt(format!(
                    "undo chain contains page {id} of another type"
                )));
            }
            ids.push(id);
            id = u64_at(&image, 16);
        }
        Ok(ids)
    }

    /// Reads back the superseded version at an undo pointer.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_undo(&self, ptr: u64, view: View) -> Result<Vec<u8>> {
        let page = ptr / UNDO_PTR_SCALE;
        let at = (ptr % UNDO_PTR_SCALE) as usize;
        let image = self.read(page, view)?;
        if image[0] != TYPE_UNDO || at < UNDO_HEADER_LEN || at + 4 > image.len() {
            return Err(corrupt(format!(
                "undo pointer {ptr} does not name a record"
            )));
        }
        let len = u32_at(&image, at) as usize;
        if at + 4 + len > image.len() {
            return Err(corrupt(format!("undo record at {ptr} runs past its page")));
        }
        Ok(image[at + 4..at + 4 + len].to_vec())
    }

    fn write_header(&mut self, txn: TxnId) -> Result<()> {
        let image = encode_header(&self.header);
        self.write(txn, 0, image)
    }

    /// Logs the first change to a page since the last checkpoint with its full image.
    fn ensure_full_image(&mut self, id: PageId, image: &[u8]) -> Result<()> {
        if !self.full_image_logged.contains(&id) {
            self.wal.append(&Record::FullPage {
                page: id,
                image: image.to_vec(),
            })?;
            self.full_image_logged.insert(id);
        }
        Ok(())
    }

    /// Analysis and redo. Afterwards `txns` holds the transactions that never
    /// finished, each with its last record.
    fn recover(&mut self, records: Vec<(Lsn, Record)>, checkpoint: Lsn) -> Result<()> {
        let start = if checkpoint == 0 {
            self.wal.base()
        } else {
            checkpoint
        };
        let records: BTreeMap<Lsn, Record> = records.into_iter().collect();
        // A checkpoint carries the commit status of everything it refers to.
        if let Some(Record::Checkpoint { commits, .. }) = records.get(&checkpoint) {
            self.commits.extend(commits.iter().copied());
        }
        // Commits after the checkpoint, and any the active log still holds.
        for (&lsn, record) in &records {
            if let Record::Commit { txn, .. } = record {
                self.commits.insert(*txn, lsn);
            }
        }

        // Analysis: transactions open at the end of the log.
        let mut open: BTreeMap<TxnId, Lsn> = BTreeMap::new();
        if checkpoint != 0 {
            match records.get(&checkpoint) {
                Some(Record::Checkpoint { active, .. }) => open.extend(active.iter().copied()),
                _ => {
                    return Err(corrupt(
                        "control file points at a checkpoint missing from the log",
                    ));
                }
            }
        }
        for (&lsn, record) in records.range(start..) {
            match record {
                Record::Commit { txn, .. } | Record::Abort { txn, .. } => {
                    open.remove(txn);
                }
                other => {
                    if let Some(txn) = other.txn() {
                        open.insert(txn, lsn);
                    }
                }
            }
        }

        // Redo: repeat every physical change the pages do not already reflect.
        for (&lsn, record) in records.range(start..) {
            match record {
                Record::FullPage { page, image } => self.redo_full_page(*page, lsn, image)?,
                Record::Update {
                    page,
                    offset,
                    after,
                    ..
                } => self.redo_bytes(*page, lsn, *offset, after)?,
                Record::Clr {
                    page,
                    offset,
                    bytes,
                    ..
                } => self.redo_bytes(*page, lsn, *offset, bytes)?,
                _ => {}
            }
        }
        self.txns = open;
        self.reload_header()
    }

    fn redo_full_page(&mut self, page: PageId, lsn: Lsn, image: &[u8]) -> Result<()> {
        let (current, valid) = self.pager.read_raw(page)?;
        if valid && lsn_of(&current) >= lsn {
            return Ok(());
        }
        let mut image = image.to_vec();
        set_lsn(&mut image, lsn);
        self.pager.install(page, image, true)
    }

    fn redo_bytes(&mut self, page: PageId, lsn: Lsn, offset: u32, bytes: &[u8]) -> Result<()> {
        let (mut current, valid) = self.pager.read_raw(page)?;
        if !valid {
            return Err(corrupt(format!(
                "page {page} is damaged and the log has no full image of it"
            )));
        }
        if lsn_of(&current) >= lsn {
            return Ok(());
        }
        let start = offset as usize;
        current[start..start + bytes.len()].copy_from_slice(bytes);
        set_lsn(&mut current, lsn);
        self.pager.install(page, current, true)
    }
}

/// The undo page that an undo pointer names.
pub(crate) fn undo_page_of(ptr: u64) -> PageId {
    ptr / UNDO_PTR_SCALE
}

/// Reads the page size from the file header, which is written at creation and never changes.
fn probe_page_size<F: VfsFile>(file: &F) -> Result<usize> {
    let mut probe = vec![0u8; crate::pager::MIN_PAGE_SIZE as usize];
    file.read_at(&mut probe, 0).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => corrupt("file is too short to hold a header"),
        _ => Error::Io(e),
    })?;
    if &probe[16..24] != MAGIC {
        return Err(corrupt("bad magic: not a RoomDB file"));
    }
    check_format_version(u32_at(&probe, 24))?;
    check_page_size(u32_at(&probe, 28))
}

/// Refuses a file whose header names another format version. Both open paths run this before any
/// checksum is read, so a file from an older format gets this message and not a checksum error.
fn check_format_version(version: u32) -> Result<()> {
    if version != FORMAT_VERSION {
        return Err(corrupt(format!(
            "unsupported format version {version}, expected {FORMAT_VERSION}"
        )));
    }
    Ok(())
}

fn encode_header(header: &Header) -> Vec<u8> {
    let mut image = vec![0u8; header.page_size];
    image[0] = TYPE_HEADER;
    image[16..24].copy_from_slice(MAGIC);
    image[24..28].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    image[28..32].copy_from_slice(&(header.page_size as u32).to_le_bytes());
    image[32] = CHECKSUM_CRC32C;
    image[40..48].copy_from_slice(&header.root.to_le_bytes());
    image[48..56].copy_from_slice(&header.page_count.to_le_bytes());
    image[56..64].copy_from_slice(&header.free_head.to_le_bytes());
    image[64..72].copy_from_slice(&header.undo_tail.to_le_bytes());
    image[72..76].copy_from_slice(&header.undo_used.to_le_bytes());
    image[80..88].copy_from_slice(&header.max_transaction_age.to_le_bytes());
    image[88..96].copy_from_slice(&header.undo_pages.to_le_bytes());
    image[96..104].copy_from_slice(&header.undo_alert_bytes.to_le_bytes());
    image[104..112].copy_from_slice(&header.undo_purge_bytes.to_le_bytes());
    image
}

fn decode_header(image: &[u8]) -> Result<Header> {
    if &image[16..24] != MAGIC {
        return Err(corrupt("header magic is wrong"));
    }
    check_format_version(u32_at(image, 24))?;
    if image[32] != CHECKSUM_CRC32C || image[0] != TYPE_HEADER {
        return Err(corrupt("header has an unknown type or checksum"));
    }
    let header = Header {
        page_size: image.len(),
        root: u64_at(image, 40),
        page_count: u64_at(image, 48),
        free_head: u64_at(image, 56),
        undo_tail: u64_at(image, 64),
        undo_used: u32_at(image, 72),
        max_transaction_age: u64_at(image, 80),
        undo_pages: u64_at(image, 88),
        undo_alert_bytes: u64_at(image, 96),
        undo_purge_bytes: u64_at(image, 104),
    };
    if header.max_transaction_age == 0 {
        return Err(corrupt("header has no transaction age limit"));
    }
    if header.undo_alert_bytes == 0 || header.undo_purge_bytes == 0 {
        return Err(corrupt("header has a zero undo threshold"));
    }
    if (header.undo_pages == 0) != (header.undo_tail == 0) || header.undo_pages > header.page_count
    {
        return Err(corrupt(
            "header undo page count disagrees with the undo chain",
        ));
    }
    if header.page_count < 2 || header.root == 0 || header.root >= header.page_count {
        return Err(corrupt("header describes an impossible tree"));
    }
    if header.undo_tail >= header.page_count {
        return Err(corrupt(
            "header names an undo page past the end of the file",
        ));
    }
    Ok(header)
}

/// The smallest byte range covering every difference between two page images.
fn changed_range(old: &[u8], new: &[u8]) -> Option<(usize, usize)> {
    let first = old.iter().zip(new).position(|(a, b)| a != b)?;
    let last = old.iter().zip(new).rposition(|(a, b)| a != b)?;
    Some((first, last + 1))
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
