/// A bound `OFFSET`. The count is constant, so the binder folds it to its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundOffset {
    /// The number of rows to skip before `LIMIT` counts. Never negative.
    pub count: u64,
}
