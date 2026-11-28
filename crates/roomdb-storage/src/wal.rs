//! The write-ahead log: an append-only file of records, each named by its LSN.
//!
//! File layout: a 64-byte header (magic, base LSN), then frames. A frame is
//! `len u32`, `crc32c u32` over the payload, then the payload. A record's LSN is
//! its byte position in the logical log, so LSNs keep growing across restarts.

use std::sync::Arc;

use roomdb_common::{Error, Result, VfsFile};

use crate::cursor::Cursor;
use crate::group_commit::GroupCommit;
use crate::pager::{PageId, corrupt, le32, le64};

/// Log sequence number: the position of a record in the logical log.
pub(crate) type Lsn = u64;
/// Transaction identifier. Assigned from the log position when the transaction begins.
pub type TxnId = u64;

const MAGIC: &[u8; 8] = b"ROOMWAL1";
pub(crate) const HEADER_LEN: u64 = 64;
/// The first LSN. Zero means "no record", wherever an LSN is optional.
pub(crate) const FIRST_LSN: Lsn = 1;

/// One entry in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    /// A change to bytes `offset..offset + before.len()` of `page`, made by `txn`.
    /// `prev` is the previous record of the same transaction.
    Update {
        txn: TxnId,
        prev: Lsn,
        page: PageId,
        offset: u32,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    /// Written when an update is undone. `bytes` is the restored content;
    /// `undo_next` is the next record of the transaction still to undo.
    Clr {
        txn: TxnId,
        prev: Lsn,
        page: PageId,
        offset: u32,
        bytes: Vec<u8>,
        undo_next: Lsn,
    },
    /// Full image of a page, logged before its first change after a checkpoint,
    /// so recovery can rebuild the page if a torn write damaged it.
    FullPage { page: PageId, image: Vec<u8> },
    /// The transaction is committed. Its records are durable once this is.
    Commit { txn: TxnId, prev: Lsn },
    /// The transaction has been rolled back completely.
    Abort { txn: TxnId, prev: Lsn },
    /// Written by a checkpoint: the transactions still open, with their last records, and
    /// the commit status of every transaction the database still refers to. Recovery and
    /// readers that start after a truncation take commit status from here.
    Checkpoint {
        active: Vec<(TxnId, Lsn)>,
        commits: Vec<(TxnId, Lsn)>,
    },
    /// Start of a transaction. Its LSN is the transaction id, so ids are unique.
    Begin { txn: TxnId },
    /// Logical record of a key operation. Undo restores `old` for `key`, or removes
    /// the key if `old` is `None`. `prev` is the transaction's last record before the
    /// operation, so undo skips the operation's physical changes.
    Op {
        txn: TxnId,
        prev: Lsn,
        key: Vec<u8>,
        old: Option<Vec<u8>>,
    },
    /// Marks an undo of an `Op` as finished. `undo_next` is the next record to undo.
    Compensate {
        txn: TxnId,
        prev: Lsn,
        undo_next: Lsn,
    },
}

impl Record {
    /// The transaction this record belongs to, if any.
    pub(crate) fn txn(&self) -> Option<TxnId> {
        match self {
            Record::Update { txn, .. }
            | Record::Clr { txn, .. }
            | Record::Commit { txn, .. }
            | Record::Abort { txn, .. }
            | Record::Begin { txn }
            | Record::Op { txn, .. }
            | Record::Compensate { txn, .. } => Some(*txn),
            Record::FullPage { .. } | Record::Checkpoint { .. } => None,
        }
    }
}

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        match self {
            Record::Update {
                txn,
                prev,
                page,
                offset,
                before,
                after,
            } => {
                b.push(1);
                put_u64(&mut b, *txn);
                put_u64(&mut b, *prev);
                put_u64(&mut b, *page);
                put_u32(&mut b, *offset);
                put_bytes(&mut b, before);
                put_bytes(&mut b, after);
            }
            Record::Clr {
                txn,
                prev,
                page,
                offset,
                bytes,
                undo_next,
            } => {
                b.push(2);
                put_u64(&mut b, *txn);
                put_u64(&mut b, *prev);
                put_u64(&mut b, *page);
                put_u32(&mut b, *offset);
                put_bytes(&mut b, bytes);
                put_u64(&mut b, *undo_next);
            }
            Record::FullPage { page, image } => {
                b.push(3);
                put_u64(&mut b, *page);
                put_bytes(&mut b, image);
            }
            Record::Commit { txn, prev } => {
                b.push(4);
                put_u64(&mut b, *txn);
                put_u64(&mut b, *prev);
            }
            Record::Abort { txn, prev } => {
                b.push(5);
                put_u64(&mut b, *txn);
                put_u64(&mut b, *prev);
            }
            Record::Checkpoint { active, commits } => {
                b.push(6);
                put_u32(&mut b, active.len() as u32);
                for (txn, last) in active {
                    put_u64(&mut b, *txn);
                    put_u64(&mut b, *last);
                }
                put_u32(&mut b, commits.len() as u32);
                for (txn, lsn) in commits {
                    put_u64(&mut b, *txn);
                    put_u64(&mut b, *lsn);
                }
            }
            Record::Begin { txn } => {
                b.push(7);
                put_u64(&mut b, *txn);
            }
            Record::Op {
                txn,
                prev,
                key,
                old,
            } => {
                b.push(8);
                put_u64(&mut b, *txn);
                put_u64(&mut b, *prev);
                put_bytes(&mut b, key);
                match old {
                    None => b.push(0),
                    Some(v) => {
                        b.push(1);
                        put_bytes(&mut b, v);
                    }
                }
            }
            Record::Compensate {
                txn,
                prev,
                undo_next,
            } => {
                b.push(9);
                put_u64(&mut b, *txn);
                put_u64(&mut b, *prev);
                put_u64(&mut b, *undo_next);
            }
        }
        b
    }

    fn decode(bytes: &[u8]) -> Result<Record> {
        let mut c = Cursor { bytes, pos: 0 };
        let record = match c.u8()? {
            1 => Record::Update {
                txn: c.u64()?,
                prev: c.u64()?,
                page: c.u64()?,
                offset: c.u32()?,
                before: c.bytes()?,
                after: c.bytes()?,
            },
            2 => Record::Clr {
                txn: c.u64()?,
                prev: c.u64()?,
                page: c.u64()?,
                offset: c.u32()?,
                bytes: c.bytes()?,
                undo_next: c.u64()?,
            },
            3 => Record::FullPage {
                page: c.u64()?,
                image: c.bytes()?,
            },
            4 => Record::Commit {
                txn: c.u64()?,
                prev: c.u64()?,
            },
            5 => Record::Abort {
                txn: c.u64()?,
                prev: c.u64()?,
            },
            6 => {
                let n = c.u32()?;
                let mut active = Vec::new();
                for _ in 0..n {
                    active.push((c.u64()?, c.u64()?));
                }
                let m = c.u32()?;
                let mut commits = Vec::new();
                for _ in 0..m {
                    commits.push((c.u64()?, c.u64()?));
                }
                Record::Checkpoint { active, commits }
            }
            7 => Record::Begin { txn: c.u64()? },
            8 => {
                let txn = c.u64()?;
                let prev = c.u64()?;
                let key = c.bytes()?;
                let old = match c.u8()? {
                    0 => None,
                    1 => Some(c.bytes()?),
                    flag => return Err(corrupt(format!("bad presence flag {flag}"))),
                };
                Record::Op {
                    txn,
                    prev,
                    key,
                    old,
                }
            }
            9 => Record::Compensate {
                txn: c.u64()?,
                prev: c.u64()?,
                undo_next: c.u64()?,
            },
            other => return Err(corrupt(format!("unknown record type {other}"))),
        };
        if c.pos != bytes.len() {
            return Err(corrupt("record has trailing bytes"));
        }
        Ok(record)
    }
}

fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(b: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(b, bytes.len() as u32);
    b.extend_from_slice(bytes);
}

/// The log. Appends go to the end of the active file; `flush` makes them durable.
///
/// There are two files. A truncation copies the live tail of the active file into the
/// other, and the control file then names the copy as active. Log positions never change,
/// so the copy keeps the same LSNs and records below the cut are simply not in it.
#[derive(Debug)]
pub(crate) struct Wal<F: VfsFile> {
    files: [F; 2],
    active: usize,
    base: Lsn,
    /// LSN the next record will get.
    end: Lsn,
    /// Owns the durable point and the leader's sync handles. See [`GroupCommit`].
    group: Arc<GroupCommit<F>>,
}

#[cfg(test)]
thread_local! {
    /// Bytes copied by log truncations so far, on this thread. Tests check copy cost.
    static COPIED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Bytes copied by log truncations so far, on this thread.
#[cfg(test)]
pub(crate) fn copied_bytes() -> u64 {
    COPIED_BYTES.with(|c| c.get())
}

/// Writes a log header naming `base` as the first LSN, and makes it durable.
fn write_header<F: VfsFile>(file: &mut F, base: Lsn) -> Result<()> {
    let mut header = vec![0u8; HEADER_LEN as usize];
    header[..8].copy_from_slice(MAGIC);
    header[8..16].copy_from_slice(&base.to_le_bytes());
    file.write_at(&header, 0)?;
    file.sync()?;
    Ok(())
}

/// Reads and checks a log header, and returns the base LSN it names.
fn read_base<F: VfsFile>(file: &F) -> Result<Lsn> {
    let mut header = [0u8; HEADER_LEN as usize];
    file.read_at(&mut header, 0).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => corrupt("log is too short to hold a header"),
        _ => Error::Io(e),
    })?;
    if &header[..8] != MAGIC {
        return Err(corrupt("bad magic: not a RoomDB log"));
    }
    Ok(le64(&header[8..16]))
}

/// Reads the length and checksum of the frame at `offset` in a log file, and checks that the
/// frame header and the payload it names lie within the file. `lsn` is the record's position,
/// for messages. Callers allocate the payload only after this check passes.
///
/// The length is read from the file, so it may be damaged. It is checked against the bytes that
/// remain after the frame header. A header that does not fit, or a length that does not fit, is
/// corruption, the same as a bad checksum.
fn read_frame_head<F: VfsFile>(file: &F, offset: u64, lsn: Lsn) -> Result<(u64, u32)> {
    let size = file.size()?;
    let Some(payload_at) = offset.checked_add(8).filter(|&at| at <= size) else {
        return Err(corrupt(format!(
            "frame header at LSN {lsn} runs past the log"
        )));
    };
    let mut head = [0u8; 8];
    file.read_at(&mut head, offset)?;
    let len = u64::from(le32(&head[..4]));
    let crc = le32(&head[4..]);
    if len > size - payload_at {
        return Err(corrupt(format!("frame at LSN {lsn} runs past the log")));
    }
    Ok((len, crc))
}

/// Reads and checks the frame at `offset` in a log file. `lsn` is the record's position, for
/// messages. The length is checked by `read_frame_head` before the payload buffer is allocated.
fn read_frame_at<F: VfsFile>(file: &F, offset: u64, lsn: Lsn) -> Result<Record> {
    let (len, crc) = read_frame_head(file, offset, lsn)?;
    let mut payload = vec![0u8; len as usize];
    file.read_at(&mut payload, offset + 8)?;
    if crc32c::crc32c(&payload) != crc {
        return Err(corrupt(format!("record at LSN {lsn} fails its checksum")));
    }
    Record::decode(&payload)
}

impl<F: VfsFile> Wal<F> {
    /// Writes a fresh, empty log header into the first file and makes it durable.
    pub(crate) fn create(mut files: [F; 2], syncs: [F; 2]) -> Result<Self> {
        write_header(&mut files[0], FIRST_LSN)?;
        Ok(Self {
            files,
            active: 0,
            base: FIRST_LSN,
            end: FIRST_LSN,
            group: Arc::new(GroupCommit::new(syncs, FIRST_LSN, 0)),
        })
    }

    /// Opens the active log file and returns every intact record in order. Scanning
    /// stops at the first damaged frame, which is how a torn tail is recognized.
    pub(crate) fn open(
        files: [F; 2],
        syncs: [F; 2],
        active: usize,
    ) -> Result<(Self, Vec<(Lsn, Record)>)> {
        let base = read_base(&files[active])?;
        let file = &files[active];
        let size = file.size()?;

        let mut records = Vec::new();
        let mut offset = HEADER_LEN;
        let mut lsn = base;
        while offset + 8 <= size {
            let mut head = [0u8; 8];
            file.read_at(&mut head, offset)?;
            let len = le32(&head[..4]) as u64;
            let crc = le32(&head[4..]);
            if len == 0 || offset + 8 + len > size {
                break;
            }
            let mut payload = vec![0u8; len as usize];
            file.read_at(&mut payload, offset + 8)?;
            if crc32c::crc32c(&payload) != crc {
                break;
            }
            let Ok(record) = Record::decode(&payload) else {
                break;
            };
            // The header's base LSN has no checksum. A base this close to u64::MAX is not a real
            // log, so refuse it rather than drop the records after it.
            let next = lsn.checked_add(8 + len).ok_or_else(|| {
                corrupt("log LSNs overflow u64: the header's base LSN is damaged")
            })?;
            records.push((lsn, record));
            offset += 8 + len;
            lsn = next;
        }
        let wal = Self {
            files,
            active,
            base,
            end: lsn,
            group: Arc::new(GroupCommit::new(syncs, lsn, active)),
        };
        Ok((wal, records))
    }

    /// Opens a log for reading. Nothing is scanned or cut off: the reader asks for the
    /// records it needs with [`Wal::read_range`].
    pub(crate) fn open_reader(files: [F; 2], syncs: [F; 2], active: usize) -> Result<Self> {
        let base = read_base(&files[active])?;
        Ok(Self {
            files,
            active,
            base,
            end: base,
            group: Arc::new(GroupCommit::new(syncs, base, active)),
        })
    }

    /// Makes `active` the file to read, after the control file has named it.
    pub(crate) fn switch_reader(&mut self, active: usize) -> Result<()> {
        self.base = read_base(&self.files[active])?;
        self.active = active;
        self.end = self.base;
        self.group.reset(self.base, active);
        Ok(())
    }

    /// The base LSN recorded in the header of log file `index`.
    pub(crate) fn base_of(&self, index: usize) -> Result<Lsn> {
        read_base(&self.files[index])
    }

    /// Index of the file records are read from and appended to.
    pub(crate) fn active(&self) -> usize {
        self.active
    }

    fn file(&self) -> &F {
        &self.files[self.active]
    }

    fn file_mut(&mut self) -> &mut F {
        &mut self.files[self.active]
    }

    /// Cuts off any damaged tail, so new records never sit beside stale bytes.
    pub(crate) fn truncate_to_end(&mut self) -> Result<()> {
        let len = self.offset_of(self.end);
        if self.file().size()? != len {
            self.file_mut().set_len(len)?;
            self.file_mut().sync()?;
        }
        Ok(())
    }

    /// The first LSN in this log.
    pub(crate) fn base(&self) -> Lsn {
        self.base
    }

    /// The LSN the next record will get.
    pub(crate) fn end(&self) -> Lsn {
        self.end
    }

    /// Records below this LSN are durable.
    pub(crate) fn durable(&self) -> Lsn {
        self.group.durable()
    }

    /// The group that shares this log's syncs. Commits wait on it without the tree lock.
    pub(crate) fn group(&self) -> Arc<GroupCommit<F>> {
        Arc::clone(&self.group)
    }

    /// Appends a record and returns its LSN. The record is not yet durable.
    pub(crate) fn append(&mut self, record: &Record) -> Result<Lsn> {
        let payload = record.encode();
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc32c::crc32c(&payload).to_le_bytes());
        frame.extend_from_slice(&payload);
        let lsn = self.end;
        let offset = self.offset_of(lsn);
        self.file_mut().write_at(&frame, offset)?;
        self.end += frame.len() as u64;
        self.group.note_appended(self.end);
        Ok(lsn)
    }

    /// Reads back the record at `lsn`, checking its frame.
    pub(crate) fn read(&mut self, lsn: Lsn) -> Result<Record> {
        if lsn < self.base || lsn >= self.end {
            return Err(corrupt(format!("LSN {lsn} is outside the log")));
        }
        self.read_frame(lsn)
    }

    /// Reads the frame at `lsn` without checking it against the end of the log.
    fn read_frame(&self, lsn: Lsn) -> Result<Record> {
        if lsn < self.base {
            return Err(corrupt(format!("LSN {lsn} is before the log")));
        }
        read_frame_at(self.file(), self.offset_of(lsn), lsn)
    }

    /// Reads the record at `lsn` from log file `index`, which need not be the active file. A
    /// reader uses it to read a checkpoint before it switches to that file.
    pub(crate) fn record_in(&self, index: usize, lsn: Lsn) -> Result<Record> {
        let base = self.base_of(index)?;
        if lsn < base {
            return Err(corrupt(format!("LSN {lsn} is before the log")));
        }
        read_frame_at(&self.files[index], HEADER_LEN + (lsn - base), lsn)
    }

    /// Reads the records whose LSNs lie in `from..until`, in order. `from` must be a
    /// frame boundary and `until` must be the end of complete frames, so a frame that
    /// does not fit or fails its checksum is corruption. Each frame's length is checked
    /// against the file size by `read_frame_head` before its payload is allocated.
    pub(crate) fn read_range(&self, from: Lsn, until: Lsn) -> Result<Vec<(Lsn, Record)>> {
        let mut records = Vec::new();
        let mut lsn = from.max(self.base);
        while lsn < until {
            let offset = self.offset_of(lsn);
            let (len, crc) = read_frame_head(self.file(), offset, lsn)?;
            if len == 0 || lsn + 8 + len > until {
                return Err(corrupt(format!("frame at LSN {lsn} runs past the log")));
            }
            let mut payload = vec![0u8; len as usize];
            self.file().read_at(&mut payload, offset + 8)?;
            if crc32c::crc32c(&payload) != crc {
                return Err(corrupt(format!("record at LSN {lsn} fails its checksum")));
            }
            records.push((lsn, Record::decode(&payload)?));
            lsn += 8 + len;
        }
        Ok(records)
    }

    /// Copies every record from `from` to the end into the inactive file, which then
    /// starts at `from`, and makes the copy durable. Returns the copy's index. The active
    /// file is only read, so a crash before the control file names the copy loses nothing.
    pub(crate) fn copy_tail_to_inactive(&mut self, from: Lsn) -> Result<usize> {
        let target = 1 - self.active;
        let source_start = self.offset_of(from);
        let source_end = self.offset_of(self.end);
        write_header(&mut self.files[target], from)?;
        let (first, second) = self.files.split_at_mut(1);
        let (src, dst) = if self.active == 0 {
            (&first[0], &mut second[0])
        } else {
            (&second[0], &mut first[0])
        };
        const CHUNK: usize = 1 << 20;
        let mut buf = vec![0u8; CHUNK];
        let mut pos = source_start;
        let mut dest = HEADER_LEN;
        while pos < source_end {
            let n = CHUNK.min((source_end - pos) as usize);
            src.read_at(&mut buf[..n], pos)?;
            dst.write_at(&buf[..n], dest)?;
            pos += n as u64;
            dest += n as u64;
        }
        // The copy ends where the source does. Anything the file held beyond that is stale
        // and must not parse as records.
        dst.set_len(dest)?;
        dst.sync()?;
        #[cfg(test)]
        COPIED_BYTES.with(|c| c.set(c.get() + dest - HEADER_LEN));
        Ok(target)
    }

    /// Makes a copy made by [`Wal::copy_tail_to_inactive`] the active file. Call only
    /// after the control file names it.
    pub(crate) fn activate(&mut self, active: usize, base: Lsn) {
        self.active = active;
        self.base = base;
        self.group.set_active(active);
    }

    /// Makes every appended record durable. Refused once a log sync has failed, so that no
    /// record of a commit that was reported failed can be made durable by this process later.
    pub(crate) fn flush(&mut self) -> Result<()> {
        self.group.check()?;
        self.file_mut().sync()?;
        self.group.mark_durable(self.end);
        Ok(())
    }

    fn offset_of(&self, lsn: Lsn) -> u64 {
        HEADER_LEN + (lsn - self.base)
    }
}

#[cfg(test)]
#[path = "wal_tests.rs"]
mod tests;
