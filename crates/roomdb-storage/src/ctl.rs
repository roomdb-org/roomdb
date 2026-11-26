//! Control file: the LSN of the last checkpoint.
//!
//! It has two 512-byte slots. Each write goes to the slot that does not hold the
//! newest value, so a torn write can damage only the value being written and the
//! previous checkpoint stays valid.

use roomdb_common::{Error, Result, VfsFile};

use crate::pager::{le32, le64};
use crate::wal::Lsn;

const MAGIC: &[u8; 8] = b"ROOMCTL1";
const SLOT_LEN: u64 = 512;
/// magic (8) + sequence (8) + LSN (8) + checksum (4).
const SLOT_BODY_LEN: usize = 28;

#[derive(Debug)]
pub(crate) struct Ctl<F: VfsFile> {
    file: F,
    seq: u64,
}

impl<F: VfsFile> Ctl<F> {
    /// Writes the first slot, with no checkpoint yet (LSN zero).
    pub(crate) fn create(mut file: F) -> Result<Self> {
        let seq = 1;
        write_slot(&mut file, seq, 0)?;
        Ok(Self { file, seq })
    }

    /// Opens the control file and returns the newest valid checkpoint LSN.
    pub(crate) fn open(file: F) -> Result<(Self, Lsn)> {
        let best = (0..2u64)
            .filter_map(|slot| read_slot(&file, slot))
            .max_by_key(|&(seq, _)| seq);
        let Some((seq, lsn)) = best else {
            return Err(Error::Corrupt(
                "control file has no valid checkpoint slot".into(),
            ));
        };
        Ok((Self { file, seq }, lsn))
    }

    /// Records `lsn` as the newest checkpoint and makes it durable.
    pub(crate) fn write(&mut self, lsn: Lsn) -> Result<()> {
        let seq = self.seq + 1;
        write_slot(&mut self.file, seq, lsn)?;
        self.seq = seq;
        Ok(())
    }
}

/// Sequence numbers alternate slots: odd ones go to slot 1, even ones to slot 0.
fn slot_offset(seq: u64) -> u64 {
    (seq % 2) * SLOT_LEN
}

fn write_slot<F: VfsFile>(file: &mut F, seq: u64, lsn: Lsn) -> Result<()> {
    let mut buf = [0u8; SLOT_BODY_LEN];
    buf[..8].copy_from_slice(MAGIC);
    buf[8..16].copy_from_slice(&seq.to_le_bytes());
    buf[16..24].copy_from_slice(&lsn.to_le_bytes());
    let crc = crc32c::crc32c(&buf[..24]);
    buf[24..28].copy_from_slice(&crc.to_le_bytes());
    file.write_at(&buf, slot_offset(seq))?;
    file.sync()?;
    Ok(())
}

fn read_slot<F: VfsFile>(file: &F, slot: u64) -> Option<(u64, Lsn)> {
    let mut buf = [0u8; SLOT_BODY_LEN];
    file.read_at(&mut buf, slot * SLOT_LEN).ok()?;
    if &buf[..8] != MAGIC {
        return None;
    }
    if crc32c::crc32c(&buf[..24]) != le32(&buf[24..28]) {
        return None;
    }
    Some((le64(&buf[8..16]), le64(&buf[16..24])))
}
