//! Control file: the LSN of the last checkpoint, and which log file is active.
//!
//! It has two 512-byte slots. Each write goes to the slot that does not hold the
//! newest value, so a torn write can damage only the value being written and the
//! previous checkpoint stays valid.

use roomdb_common::{Error, Result, VfsFile};

use crate::pager::{le32, le64};
use crate::wal::Lsn;

const MAGIC: &[u8; 8] = b"ROOMCTL2";
const SLOT_LEN: u64 = 512;
/// magic (8) + sequence (8) + LSN (8) + active log (8) + checksum (4).
const SLOT_BODY_LEN: usize = 36;

/// What the control file records: the newest checkpoint, and the active log file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) checkpoint: Lsn,
    pub(crate) active: usize,
}

#[derive(Debug)]
pub(crate) struct Ctl<F: VfsFile> {
    file: F,
    seq: u64,
}

impl<F: VfsFile> Ctl<F> {
    /// Writes the first slot: no checkpoint yet, and the first log file active.
    pub(crate) fn create(mut file: F) -> Result<Self> {
        let seq = 1;
        write_slot(
            &mut file,
            seq,
            State {
                checkpoint: 0,
                active: 0,
            },
        )?;
        Ok(Self { file, seq })
    }

    /// Opens the control file and returns the newest valid state.
    pub(crate) fn open(file: F) -> Result<(Self, State)> {
        let best = (0..2u64)
            .filter_map(|slot| read_slot(&file, slot))
            .max_by_key(|&(seq, _)| seq);
        let Some((seq, state)) = best else {
            return Err(Error::Corrupt(
                "control file has no valid checkpoint slot".into(),
            ));
        };
        Ok((Self { file, seq }, state))
    }

    /// Reads the newest valid state from the file, as another process may have written it.
    pub(crate) fn current(&self) -> Result<State> {
        let best = (0..2u64)
            .filter_map(|slot| read_slot(&self.file, slot))
            .max_by_key(|&(seq, _)| seq);
        match best {
            Some((_, state)) => Ok(state),
            None => Err(Error::Corrupt(
                "control file has no valid checkpoint slot".into(),
            )),
        }
    }

    /// Records `state` as the newest and makes it durable.
    pub(crate) fn write(&mut self, state: State) -> Result<()> {
        let seq = self.seq + 1;
        write_slot(&mut self.file, seq, state)?;
        self.seq = seq;
        Ok(())
    }
}

/// Sequence numbers alternate slots: odd ones go to slot 1, even ones to slot 0.
fn slot_offset(seq: u64) -> u64 {
    (seq % 2) * SLOT_LEN
}

fn write_slot<F: VfsFile>(file: &mut F, seq: u64, state: State) -> Result<()> {
    let mut buf = [0u8; SLOT_BODY_LEN];
    buf[..8].copy_from_slice(MAGIC);
    buf[8..16].copy_from_slice(&seq.to_le_bytes());
    buf[16..24].copy_from_slice(&state.checkpoint.to_le_bytes());
    buf[24..32].copy_from_slice(&(state.active as u64).to_le_bytes());
    let crc = crc32c::crc32c(&buf[..32]);
    buf[32..36].copy_from_slice(&crc.to_le_bytes());
    file.write_at(&buf, slot_offset(seq))?;
    file.sync()?;
    Ok(())
}

fn read_slot<F: VfsFile>(file: &F, slot: u64) -> Option<(u64, State)> {
    let mut buf = [0u8; SLOT_BODY_LEN];
    file.read_at(&mut buf, slot * SLOT_LEN).ok()?;
    if &buf[..8] != MAGIC {
        return None;
    }
    if crc32c::crc32c(&buf[..32]) != le32(&buf[32..36]) {
        return None;
    }
    let active = le64(&buf[24..32]);
    if active > 1 {
        return None;
    }
    Some((
        le64(&buf[8..16]),
        State {
            checkpoint: le64(&buf[16..24]),
            active: active as usize,
        },
    ))
}
