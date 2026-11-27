//! The write-ahead log: an append-only file of records, each named by its LSN.
//!
//! File layout: a 64-byte header (magic, base LSN), then frames. A frame is
//! `len u32`, `crc32c u32` over the payload, then the payload. A record's LSN is
//! its byte position in the logical log, so LSNs keep growing across restarts.

use roomdb_common::{Error, Result, VfsFile};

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
    /// Written by a checkpoint: the transactions still open, with their last records.
    Checkpoint { active: Vec<(TxnId, Lsn)> },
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
            Record::Checkpoint { active } => {
                b.push(6);
                put_u32(&mut b, active.len() as u32);
                for (txn, last) in active {
                    put_u64(&mut b, *txn);
                    put_u64(&mut b, *last);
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
                Record::Checkpoint { active }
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

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| corrupt("record is truncated"))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(le32(self.take(4)?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(le64(self.take(8)?))
    }

    fn bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }
}

/// The log file. Appends go to the end; `flush` makes them durable.
#[derive(Debug)]
pub(crate) struct Wal<F: VfsFile> {
    file: F,
    base: Lsn,
    /// LSN the next record will get.
    end: Lsn,
    /// Records below this LSN are durable.
    durable: Lsn,
}

impl<F: VfsFile> Wal<F> {
    /// Writes a fresh, empty log header and makes it durable.
    pub(crate) fn create(mut file: F) -> Result<Self> {
        let mut header = vec![0u8; HEADER_LEN as usize];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&FIRST_LSN.to_le_bytes());
        file.write_at(&header, 0)?;
        file.sync()?;
        Ok(Self {
            file,
            base: FIRST_LSN,
            end: FIRST_LSN,
            durable: FIRST_LSN,
        })
    }

    /// Opens an existing log and returns every intact record in order. Scanning
    /// stops at the first damaged frame, which is how a torn tail is recognized.
    pub(crate) fn open(file: F) -> Result<(Self, Vec<(Lsn, Record)>)> {
        let mut header = [0u8; HEADER_LEN as usize];
        file.read_at(&mut header, 0).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => corrupt("log is too short to hold a header"),
            _ => Error::Io(e),
        })?;
        if &header[..8] != MAGIC {
            return Err(corrupt("bad magic: not a RoomDB log"));
        }
        let base = le64(&header[8..16]);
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
            records.push((lsn, record));
            offset += 8 + len;
            lsn += 8 + len;
        }
        let wal = Self {
            file,
            base,
            end: lsn,
            durable: lsn,
        };
        Ok((wal, records))
    }

    /// Cuts off any damaged tail, so new records never sit beside stale bytes.
    pub(crate) fn truncate_to_end(&mut self) -> Result<()> {
        let len = self.offset_of(self.end);
        if self.file.size()? != len {
            self.file.set_len(len)?;
            self.file.sync()?;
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
        self.durable
    }

    /// Appends a record and returns its LSN. The record is not yet durable.
    pub(crate) fn append(&mut self, record: &Record) -> Result<Lsn> {
        let payload = record.encode();
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc32c::crc32c(&payload).to_le_bytes());
        frame.extend_from_slice(&payload);
        let lsn = self.end;
        self.file.write_at(&frame, self.offset_of(lsn))?;
        self.end += frame.len() as u64;
        Ok(lsn)
    }

    /// Reads back the record at `lsn`, checking its frame.
    pub(crate) fn read(&mut self, lsn: Lsn) -> Result<Record> {
        if lsn < self.base || lsn >= self.end {
            return Err(corrupt(format!("LSN {lsn} is outside the log")));
        }
        let offset = self.offset_of(lsn);
        let mut head = [0u8; 8];
        self.file.read_at(&mut head, offset)?;
        let len = le32(&head[..4]) as usize;
        let crc = le32(&head[4..]);
        let mut payload = vec![0u8; len];
        self.file.read_at(&mut payload, offset + 8)?;
        if crc32c::crc32c(&payload) != crc {
            return Err(corrupt(format!("record at LSN {lsn} fails its checksum")));
        }
        Record::decode(&payload)
    }

    /// Opens a log for reading. Nothing is scanned or cut off: the reader asks for the
    /// records it needs with [`Wal::read_range`].
    pub(crate) fn open_reader(file: F) -> Result<Self> {
        let mut header = [0u8; HEADER_LEN as usize];
        file.read_at(&mut header, 0).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => corrupt("log is too short to hold a header"),
            _ => Error::Io(e),
        })?;
        if &header[..8] != MAGIC {
            return Err(corrupt("bad magic: not a RoomDB log"));
        }
        let base = le64(&header[8..16]);
        Ok(Self {
            file,
            base,
            end: base,
            durable: base,
        })
    }

    /// Reads the records whose LSNs lie in `from..until`, in order. `from` must be a
    /// frame boundary and `until` must be the end of complete frames, so a frame that
    /// does not fit or fails its checksum is corruption.
    pub(crate) fn read_range(&self, from: Lsn, until: Lsn) -> Result<Vec<(Lsn, Record)>> {
        let mut records = Vec::new();
        let mut lsn = from.max(self.base);
        while lsn < until {
            let offset = self.offset_of(lsn);
            let mut head = [0u8; 8];
            self.file.read_at(&mut head, offset)?;
            let len = le32(&head[..4]) as u64;
            let crc = le32(&head[4..]);
            if len == 0 || lsn + 8 + len > until {
                return Err(corrupt(format!("frame at LSN {lsn} runs past the log")));
            }
            let mut payload = vec![0u8; len as usize];
            self.file.read_at(&mut payload, offset + 8)?;
            if crc32c::crc32c(&payload) != crc {
                return Err(corrupt(format!("record at LSN {lsn} fails its checksum")));
            }
            records.push((lsn, Record::decode(&payload)?));
            lsn += 8 + len;
        }
        Ok(records)
    }

    /// Makes every appended record durable.
    pub(crate) fn flush(&mut self) -> Result<()> {
        self.file.sync()?;
        self.durable = self.end;
        Ok(())
    }

    fn offset_of(&self, lsn: Lsn) -> u64 {
        HEADER_LEN + (lsn - self.base)
    }
}
