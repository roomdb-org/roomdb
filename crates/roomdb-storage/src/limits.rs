/// Settings written into the file header at creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) max_transaction_age: u64,
    pub(crate) undo_alert_bytes: u64,
    pub(crate) undo_purge_bytes: u64,
}
