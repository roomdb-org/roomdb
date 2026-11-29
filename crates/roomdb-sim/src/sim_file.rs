use crate::Op;
use crate::SimRegion;
use crate::charge;
use crate::disk_state::DiskState;
use crate::file_state::FileState;
use roomdb_common::{LockMode, SharedRegion, VfsFile};
use std::io;
use std::sync::{Arc, Mutex, atomic::AtomicU64};

/// Handle to one file on a [`SimVfs`].
#[derive(Debug)]
pub struct SimFile {
    pub(crate) disk: Arc<Mutex<DiskState>>,
    pub(crate) name: String,
    /// The handle's identity for locks. Two handles on one file are two processes.
    pub(crate) owner: u64,
}

impl Drop for SimFile {
    fn drop(&mut self) {
        // A closed handle is a closed file description: its locks go with it.
        let _ = self.unlock();
    }
}

impl SimFile {
    pub(crate) fn with_state<T>(&self, f: impl FnOnce(&mut FileState) -> T) -> io::Result<T> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match disk.files.get_mut(&self.name) {
            Some(state) => Ok(f(state)),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "file was removed")),
        }
    }

    /// Like `with_state`, for a mutating operation: the operation is charged against any armed
    /// fault before it touches the file, under the same lock.
    pub(crate) fn with_state_mut<T>(&self, f: impl FnOnce(&mut FileState) -> T) -> io::Result<T> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        charge(&mut disk)?;
        match disk.files.get_mut(&self.name) {
            Some(state) => Ok(f(state)),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "file was removed")),
        }
    }
}

impl VfsFile for SimFile {
    fn size(&self) -> io::Result<u64> {
        self.with_state(|s| s.live.len() as u64)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.with_state(|s| {
            let start = offset as usize;
            let end = start.checked_add(buf.len()).filter(|&e| e <= s.live.len());
            match end {
                Some(end) => {
                    buf.copy_from_slice(&s.live[start..end]);
                    Ok(())
                }
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read past end",
                )),
            }
        })?
    }

    fn write_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.with_state_mut(|s| {
            let op = Op::Write {
                offset,
                data: buf.to_vec(),
            };
            FileState::apply(&mut s.live, &op);
            s.pending.push(op);
        })
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.with_state_mut(|s| {
            let op = Op::SetLen(len);
            FileState::apply(&mut s.live, &op);
            s.pending.push(op);
        })
    }

    fn sync(&mut self) -> io::Result<()> {
        // An armed sync fault fails this sync and leaves the pending operations pending, so none
        // of them becomes durable.
        {
            let mut disk = self
                .disk
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if std::mem::take(&mut disk.fail_next_sync) {
                return Err(io::Error::other("injected fault: log sync failed"));
            }
        }
        // Applying only the pending operations keeps sync proportional to the
        // data written, not to the file size.
        self.with_state_mut(|s| {
            let FileState {
                durable, pending, ..
            } = s;
            for op in pending.drain(..) {
                FileState::apply(durable, &op);
            }
        })?;
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        disk.syncs += 1;
        Ok(())
    }

    fn lock(&mut self, mode: LockMode) -> io::Result<()> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let holders = disk.locks.entry(self.name.clone()).or_default();
        let conflict = holders.iter().any(|(&other, &held)| {
            other != self.owner && (mode == LockMode::Exclusive || held == LockMode::Exclusive)
        });
        if conflict {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "file is locked"));
        }
        holders.insert(self.owner, mode);
        Ok(())
    }

    fn unlock(&mut self) -> io::Result<()> {
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(holders) = disk.locks.get_mut(&self.name) {
            holders.remove(&self.owner);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clock_nanos
    }

    fn map_shared(&mut self, len: usize) -> io::Result<Box<dyn SharedRegion>> {
        if len == 0 || !len.is_multiple_of(8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared region length must be a non-zero multiple of 8",
            ));
        }
        let mut disk = self
            .disk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !disk.files.contains_key(&self.name) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "file was removed"));
        }
        let words = disk
            .shm
            .entry(self.name.clone())
            .or_insert_with(|| Arc::new((0..len / 8).map(|_| AtomicU64::new(0)).collect()));
        if words.len() * 8 != len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared region is already mapped with another length",
            ));
        }
        Ok(Box::new(SimRegion {
            words: Arc::clone(words),
        }))
    }
}
