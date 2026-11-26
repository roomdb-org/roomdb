//! Storage engine: pages, the log and the control file, with transactions,
//! checkpoints and crash recovery.
//!
//! The protocol:
//!
//! * Each page change in a transaction is logged before it is applied in memory.
//!   The first change to a page after a checkpoint also logs the page's full
//!   image, so recovery can rebuild a page that a torn write damaged.
//! * Commit makes the log durable. A page reaches the data file only after the log
//!   records that describe it are durable, so uncommitted changes sit in memory
//!   until a checkpoint writes them out.
//! * Recovery redoes the log from the last checkpoint, then undoes transactions that
//!   never committed. Undo logs compensation records, so a crash during recovery
//!   is safe to recover from again.
//!
//! Limitation: the log is never truncated, so recovery time grows with history.

use std::collections::{BTreeMap, BTreeSet};

use roomdb_common::{Error, Result, VfsFile};

use crate::ctl::Ctl;
use crate::node::Node;
use crate::pager::{
    PAGE_HEADER_LEN, PageId, Pager, TYPE_FREE, check_page_size, corrupt, lsn_of, set_lsn, u32_at,
    u64_at,
};
use crate::wal::{Lsn, Record, TxnId, Wal};

const MAGIC: &[u8; 8] = b"ROOMDB01";
const FORMAT_VERSION: u32 = 1;
const CHECKSUM_CRC32C: u8 = 1;
const TYPE_HEADER: u8 = 0xF0;

/// The file header, held in page 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) page_size: usize,
    pub(crate) root: PageId,
    pub(crate) page_count: u64,
    pub(crate) free_head: PageId,
}

#[derive(Debug, Clone, Copy)]
struct ActiveTxn {
    id: TxnId,
    /// The transaction's most recent record, or zero if it has none yet.
    last: Lsn,
}

#[derive(Debug)]
pub(crate) struct Engine<F: VfsFile> {
    pager: Pager<F>,
    wal: Wal<F>,
    ctl: Ctl<F>,
    header: Header,
    txn: Option<ActiveTxn>,
    /// Pages whose full image is in the log since the last checkpoint.
    full_image_logged: BTreeSet<PageId>,
}

impl<F: VfsFile> Engine<F> {
    /// Formats a new database into three empty files.
    pub(crate) fn create(
        data: F,
        wal_file: F,
        ctl_file: F,
        page_size: usize,
        cache_pages: usize,
    ) -> Result<Self> {
        let wal = Wal::create(wal_file)?;
        let ctl = Ctl::create(ctl_file)?;
        let header = Header {
            page_size,
            root: 1,
            page_count: 2,
            free_head: 0,
        };
        let durable = wal.durable();
        let mut engine = Self {
            pager: Pager::new(data, page_size, cache_pages, durable),
            wal,
            ctl,
            header,
            txn: None,
            full_image_logged: BTreeSet::new(),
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

    /// Opens an existing database and recovers it if the last run did not shut down cleanly.
    pub(crate) fn open(data: F, wal_file: F, ctl_file: F, cache_pages: usize) -> Result<Self> {
        let (ctl, checkpoint) = Ctl::open(ctl_file)?;
        let (mut wal, records) = Wal::open(wal_file)?;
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
            },
            txn: None,
            full_image_logged: BTreeSet::new(),
        };
        engine.recover(records, checkpoint)?;
        Ok(engine)
    }

    pub(crate) fn header(&self) -> Header {
        self.header
    }

    /// Reads a page, checking its checksum.
    pub(crate) fn read(&mut self, id: PageId) -> Result<Vec<u8>> {
        self.pager.read(id)
    }

    /// Starts a transaction. Only one may be open at a time.
    pub(crate) fn begin(&mut self) -> Result<()> {
        if self.txn.is_some() {
            return Err(Error::TransactionActive);
        }
        self.txn = Some(ActiveTxn {
            id: self.wal.end(),
            last: 0,
        });
        Ok(())
    }

    /// Commits the open transaction. Returns once its changes are durable in the log.
    pub(crate) fn commit(&mut self) -> Result<()> {
        let txn = self.txn.take().ok_or(Error::NoTransaction)?;
        self.wal.append(&Record::Commit {
            txn: txn.id,
            prev: txn.last,
        })?;
        self.wal.flush()?;
        self.pager.set_durable(self.wal.durable());
        self.pager.trim()
    }

    /// Rolls back the open transaction by undoing its changes.
    pub(crate) fn rollback(&mut self) -> Result<()> {
        let txn = self.txn.take().ok_or(Error::NoTransaction)?;
        self.undo_txn(txn.id, txn.last)?;
        self.header = decode_header(&self.pager.read(0)?)?;
        self.pager.trim()
    }

    /// Writes a checkpoint: flushes dirty pages, then records where recovery may start.
    /// Works with a transaction open; its uncommitted changes are written out too,
    /// and recovery undoes them if they never commit.
    pub(crate) fn checkpoint(&mut self) -> Result<()> {
        self.wal.flush()?;
        self.pager.set_durable(self.wal.durable());
        self.pager.flush_all()?;
        self.pager.sync_data()?;

        let active = self.txn.map(|t| vec![(t.id, t.last)]).unwrap_or_default();
        let lsn = self.wal.append(&Record::Checkpoint { active })?;
        self.wal.flush()?;
        self.pager.set_durable(self.wal.durable());
        self.ctl.write(lsn)?;
        self.full_image_logged.clear();
        Ok(())
    }

    /// Changes a page inside the open transaction. Logs the change before applying it.
    pub(crate) fn write(&mut self, id: PageId, new: Vec<u8>) -> Result<()> {
        let txn = self.txn.ok_or(Error::NoTransaction)?;
        let mut old = self.pager.read(id)?;
        let mut new = new;
        // The checksum and LSN belong to the storage layer, not the node code.
        new[4..16].copy_from_slice(&old[4..16]);
        let Some((start, end)) = changed_range(&old, &new) else {
            return Ok(());
        };
        if !self.full_image_logged.contains(&id) {
            self.wal.append(&Record::FullPage {
                page: id,
                image: old.clone(),
            })?;
            self.full_image_logged.insert(id);
        }
        let lsn = self.wal.append(&Record::Update {
            txn: txn.id,
            prev: txn.last,
            page: id,
            offset: start as u32,
            before: old[start..end].to_vec(),
            after: new[start..end].to_vec(),
        })?;
        self.txn = Some(ActiveTxn {
            id: txn.id,
            last: lsn,
        });
        old[start..end].copy_from_slice(&new[start..end]);
        set_lsn(&mut old, lsn);
        self.pager.install(id, old, true)
    }

    /// Returns a page id for new contents, reusing a freed page if one exists.
    /// Must run inside a transaction.
    pub(crate) fn allocate(&mut self) -> Result<PageId> {
        self.txn.ok_or(Error::NoTransaction)?;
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
        self.write_header()?;
        Ok(id)
    }

    /// Puts a page on the free list.
    pub(crate) fn free(&mut self, id: PageId) -> Result<()> {
        let mut image = vec![0u8; self.header.page_size];
        image[0] = TYPE_FREE;
        image[PAGE_HEADER_LEN..PAGE_HEADER_LEN + 8]
            .copy_from_slice(&self.header.free_head.to_le_bytes());
        self.write(id, image)?;
        self.header.free_head = id;
        self.write_header()
    }

    pub(crate) fn set_root(&mut self, root: PageId) -> Result<()> {
        self.header.root = root;
        self.write_header()
    }

    /// Page ids on the free list, in list order. Used by consistency checks.
    pub(crate) fn free_list(&mut self) -> Result<Vec<PageId>> {
        let mut ids = Vec::new();
        let mut id = self.header.free_head;
        while id != 0 {
            if ids.len() as u64 > self.header.page_count {
                return Err(corrupt("free list is longer than the file"));
            }
            ids.push(id);
            let image = self.pager.read(id)?;
            if image[0] != TYPE_FREE {
                return Err(corrupt(format!("free list contains live page {id}")));
            }
            id = u64_at(&image, PAGE_HEADER_LEN);
        }
        Ok(ids)
    }

    fn write_header(&mut self) -> Result<()> {
        let image = encode_header(&self.header);
        self.write(0, image)
    }

    /// Undoes a transaction's updates from `last` backwards, logging a compensation
    /// record for each, then logs the abort.
    fn undo_txn(&mut self, txn: TxnId, last: Lsn) -> Result<()> {
        let mut chain_last = last;
        let mut next = last;
        while next != 0 {
            match self.wal.read(next)? {
                Record::Update {
                    prev,
                    page,
                    offset,
                    before,
                    ..
                } => {
                    let mut image = self.pager.read(page)?;
                    if !self.full_image_logged.contains(&page) {
                        self.wal.append(&Record::FullPage {
                            page,
                            image: image.clone(),
                        })?;
                        self.full_image_logged.insert(page);
                    }
                    let lsn = self.wal.append(&Record::Clr {
                        txn,
                        prev: chain_last,
                        page,
                        offset,
                        bytes: before.clone(),
                        undo_next: prev,
                    })?;
                    let start = offset as usize;
                    image[start..start + before.len()].copy_from_slice(&before);
                    set_lsn(&mut image, lsn);
                    self.pager.install(page, image, true)?;
                    chain_last = lsn;
                    next = prev;
                }
                Record::Clr { undo_next, .. } => next = undo_next,
                other => {
                    return Err(corrupt(format!(
                        "undo of transaction {txn} reached {other:?}"
                    )));
                }
            }
        }
        self.wal.append(&Record::Abort {
            txn,
            prev: chain_last,
        })?;
        Ok(())
    }

    /// Analysis, redo and undo, then a checkpoint that makes the recovered state durable.
    fn recover(&mut self, records: Vec<(Lsn, Record)>, checkpoint: Lsn) -> Result<()> {
        let start = if checkpoint == 0 {
            self.wal.base()
        } else {
            checkpoint
        };
        let records: BTreeMap<Lsn, Record> = records.into_iter().collect();

        // Analysis: which transactions were open when the log ends.
        let mut open: BTreeMap<TxnId, Lsn> = BTreeMap::new();
        if checkpoint != 0 {
            match records.get(&checkpoint) {
                Some(Record::Checkpoint { active }) => open.extend(active.iter().copied()),
                _ => {
                    return Err(corrupt(
                        "control file points at a checkpoint missing from the log",
                    ));
                }
            }
        }
        for (&lsn, record) in records.range(start..) {
            match record {
                Record::Update { txn, .. } | Record::Clr { txn, .. } => {
                    open.insert(*txn, lsn);
                }
                Record::Commit { txn, .. } | Record::Abort { txn, .. } => {
                    open.remove(txn);
                }
                Record::FullPage { .. } | Record::Checkpoint { .. } => {}
            }
        }

        // Redo: repeat every logged change that the pages do not already reflect.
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
        self.reload_header()?;

        // Undo: roll back whatever never committed, most recent first.
        let mut losers: Vec<(TxnId, Lsn)> = open.into_iter().collect();
        losers.sort_by_key(|&(_, lsn)| std::cmp::Reverse(lsn));
        for (txn, last) in losers {
            self.undo_txn(txn, last)?;
        }
        self.reload_header()?;

        self.checkpoint()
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

    fn reload_header(&mut self) -> Result<()> {
        self.header = decode_header(&self.pager.read(0)?)?;
        Ok(())
    }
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
    check_page_size(u32_at(&probe, 28))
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
    image
}

fn decode_header(image: &[u8]) -> Result<Header> {
    if &image[16..24] != MAGIC {
        return Err(corrupt("header magic is wrong"));
    }
    let version = u32_at(image, 24);
    if version != FORMAT_VERSION {
        return Err(corrupt(format!("unsupported format version {version}")));
    }
    if image[32] != CHECKSUM_CRC32C || image[0] != TYPE_HEADER {
        return Err(corrupt("header has an unknown type or checksum"));
    }
    let header = Header {
        page_size: image.len(),
        root: u64_at(image, 40),
        page_count: u64_at(image, 48),
        free_head: u64_at(image, 56),
    };
    if header.page_count < 2 || header.root == 0 || header.root >= header.page_count {
        return Err(corrupt("header describes an impossible tree"));
    }
    Ok(header)
}

/// The smallest byte range covering every difference between two page images.
fn changed_range(old: &[u8], new: &[u8]) -> Option<(usize, usize)> {
    let first = old.iter().zip(new).position(|(a, b)| a != b)?;
    let last = old.iter().zip(new).rposition(|(a, b)| a != b)?;
    Some((first, last + 1))
}
