use std::time::Duration;

/// Settings for creating or opening a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Page size in bytes, used only when creating: a power of two from 4096 to 65536.
    pub page_size: u32,
    /// Pages held in memory. Minimum 2; larger values trade memory for fewer reads.
    pub cache_pages: usize,
    /// How long a snapshot read by another process may stay open before the writer
    /// expires it, so it cannot block checkpoints for longer than this. Used only when
    /// creating: the value is stored in the file. Default ten minutes.
    pub max_transaction_age: Duration,
    /// Undo size in bytes above which [`Database::undo_over_alert`] reports true. Used only
    /// when creating: stored in the file. Default 1 GiB.
    pub undo_alert_bytes: u64,
    /// Undo size in bytes above which the writer purges on its own, at the end of a write or
    /// transaction. Used only when creating: stored in the file. Default 512 MiB, half the alert:
    /// routine growth is reclaimed before it reaches the alert, and the alert fires only when
    /// purge cannot keep up (a reader or an open transaction holds old versions back).
    pub undo_purge_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 8192,
            cache_pages: 1024,
            max_transaction_age: Duration::from_secs(10 * 60),
            undo_alert_bytes: 1 << 30,
            undo_purge_bytes: 1 << 29,
        }
    }
}
