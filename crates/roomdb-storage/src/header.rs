use crate::pager::PageId;

/// The file header, held in page 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) page_size: usize,
    pub(crate) root: PageId,
    pub(crate) page_count: u64,
    pub(crate) free_head: PageId,
    /// Undo page that receives the next superseded version. Zero before the first.
    pub(crate) undo_tail: PageId,
    /// Bytes used in the tail undo page, after its header.
    pub(crate) undo_used: u32,
    /// How long a reader in another process may hold a snapshot before the writer expires it.
    pub(crate) max_transaction_age: u64,
    /// Undo pages in the chain, tail included. Changed in the same write as `undo_tail`, so
    /// the undo size is known without walking the chain. Zero exactly when `undo_tail` is zero.
    pub(crate) undo_pages: u64,
    /// Undo size in bytes above which an alert is raised. Never zero.
    pub(crate) undo_alert_bytes: u64,
    /// Undo size in bytes above which the writer purges on its own. Never zero.
    pub(crate) undo_purge_bytes: u64,
}
