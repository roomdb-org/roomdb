//! Group commit: several commits share one log sync.
//!
//! A commit appends its record under the tree lock, then waits here for the log to be durable
//! past that record, with the tree lock released. One waiter becomes the leader: it reads how far
//! the log has been appended, syncs the active file, and publishes that point as durable. Every
//! commit that appended before the sync started is covered by it, so commits that arrive together
//! share one sync. The others sleep on the condition variable until the durable point passes them.
//!
//! The leader syncs through its own handles to the log files, not the ones the tree appends
//! through. A sync therefore needs no tree lock, and appends can go on while it runs.
//!
//! Lock order: the tree lock may be held while this struct's mutex is taken, never the reverse.
//! The state mutex is never held across a sync. The file mutex is held only by the leader during
//! its sync, and nothing takes the state mutex while holding it. A waiter holds no lock while it
//! sleeps unless it is an inline waiter (`BTree::commit`), which holds the tree lock and waits
//! only for a leader that needs no lock from it.

use std::io;
use std::sync::{Condvar, Mutex, MutexGuard};

use roomdb_common::{Error, Result, VfsFile};

use crate::group_state::GroupState;
use crate::wal::Lsn;

/// Shares log syncs between commits. See the module docs for the protocol and the lock order.
#[derive(Debug)]
pub struct GroupCommit<F: VfsFile> {
    state: Mutex<GroupState>,
    /// Woken when a sync finishes, or the durable point moves.
    woken: Condvar,
    /// The log files, opened separately from the tree's handles. Only the leader locks this.
    files: Mutex<[F; 2]>,
}

impl<F: VfsFile> GroupCommit<F> {
    /// A group for a log whose records below `lsn` are durable, in file `active`.
    pub(crate) fn new(files: [F; 2], lsn: Lsn, active: usize) -> Self {
        Self {
            state: Mutex::new(GroupState {
                appended: lsn,
                durable: lsn,
                active,
                syncing: false,
                failed: None,
            }),
            woken: Condvar::new(),
            files: Mutex::new(files),
        }
    }

    fn state(&self) -> MutexGuard<'_, GroupState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records that the log holds records below `end`. Called by the appender after the bytes are
    /// written.
    pub(crate) fn note_appended(&self, end: Lsn) {
        let mut state = self.state();
        state.appended = state.appended.max(end);
    }

    /// Records that everything below `end` is durable. Called by a sync the tree ran itself.
    pub(crate) fn mark_durable(&self, end: Lsn) {
        let mut state = self.state();
        if end > state.durable {
            state.durable = end;
            self.woken.notify_all();
        }
    }

    /// Records that the newest records are now in file `active`.
    pub(crate) fn set_active(&self, active: usize) {
        self.state().active = active;
    }

    /// Restarts the group at `lsn`, with nothing appended beyond it. A read-only log uses this when
    /// it moves to another file.
    pub(crate) fn reset(&self, lsn: Lsn, active: usize) {
        let mut state = self.state();
        state.appended = lsn;
        state.durable = lsn;
        state.active = active;
        self.woken.notify_all();
    }

    /// Records below this LSN are durable.
    pub(crate) fn durable(&self) -> Lsn {
        self.state().durable
    }

    /// Fails if an earlier sync failed. New commits check this before they append.
    pub(crate) fn check(&self) -> Result<()> {
        match &self.state().failed {
            Some(message) => Err(sync_failed(message)),
            None => Ok(()),
        }
    }

    /// Returns once every record below `end` is durable. The caller must have appended the record
    /// that ends at `end`. Called without the tree lock, except by an inline waiter (see the
    /// module docs).
    pub fn wait_durable(&self, end: Lsn) -> Result<()> {
        let mut state = self.state();
        loop {
            if state.durable >= end {
                return Ok(());
            }
            if let Some(message) = &state.failed {
                return Err(sync_failed(message));
            }
            if state.syncing {
                state = self
                    .woken
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            // Lead a sync. Everything appended so far is in the file, so the sync covers it all.
            state.syncing = true;
            let target = state.appended;
            let index = state.active;
            drop(state);
            let result = {
                let mut files = self
                    .files
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                files[index].sync()
            };
            state = self.state();
            state.syncing = false;
            match result {
                Ok(()) => state.durable = state.durable.max(target),
                Err(e) => state.failed = Some(e.to_string()),
            }
            self.woken.notify_all();
        }
    }
}

fn sync_failed(message: &str) -> Error {
    Error::Io(io::Error::other(format!(
        "log sync failed earlier; the database refuses further commits: {message}"
    )))
}

#[cfg(test)]
#[path = "group_commit_tests.rs"]
mod tests;
