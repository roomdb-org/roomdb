use crate::value::Value;

/// One row that a statement wrote: the row before it, if any, and the row after it, if any. An
/// INSERT has only `new`, a DELETE only `old`, and an UPDATE both. Each row holds one value per
/// column of `table`, typed as the column is.
///
/// The statement-end checks read these changes to find the keys that a statement changed and the
/// rows that it wrote.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RowChange {
    /// The table.
    pub(crate) table: String,
    /// The row before the statement, if it was removed or replaced.
    pub(crate) old: Option<Vec<Value>>,
    /// The row after the statement, if one was written.
    pub(crate) new: Option<Vec<Value>>,
}
