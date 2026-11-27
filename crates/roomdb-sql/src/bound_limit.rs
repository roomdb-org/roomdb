/// A bound `LIMIT`. The count is constant, so the binder folds it to its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundLimit {
    /// The number of rows to keep. Never negative.
    pub count: u64,
}
