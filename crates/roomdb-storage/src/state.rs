use crate::wal::Lsn;

/// What the control file records: the newest checkpoint, and the active log file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) checkpoint: Lsn,
    pub(crate) active: usize,
}
