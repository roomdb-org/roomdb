//! What a successfully executed statement returns.

use crate::result_set::ResultSet;

/// The result of one statement run by [`crate::execute`].
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// A SELECT, with its columns and rows.
    Rows(ResultSet),
    /// An INSERT, UPDATE or DELETE, with the number of rows it wrote or removed.
    Affected(u64),
    /// A CREATE or DROP statement. It returns nothing.
    Ddl,
}
