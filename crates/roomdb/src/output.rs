//! What a successfully executed statement returns.

use crate::result_set::ResultSet;

/// The kind of an [`Output`]. The enum is `#[non_exhaustive]`, so a match needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OutputKind {
    /// A SELECT, read with [`Output::rows`].
    Rows,
    /// An INSERT, UPDATE or DELETE, read with [`Output::affected`].
    Affected,
    /// A CREATE or DROP statement. It returns nothing.
    Ddl,
}

#[derive(Debug, Clone, PartialEq)]
enum Body {
    Rows(ResultSet),
    Affected(u64),
    Ddl,
}

/// The result of one statement run by [`crate::Database::execute`] or one of its handles.
///
/// Check [`Output::kind`] first. A row set is read with [`Output::rows`], and a count of changed
/// rows with [`Output::affected`]. Each accessor returns `None` for the other kinds.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    body: Body,
}

impl Output {
    pub(crate) fn from_sql(output: roomdb_sql::Output) -> Self {
        let body = match output {
            roomdb_sql::Output::Rows(rows) => Body::Rows(ResultSet::from_sql(rows)),
            roomdb_sql::Output::Affected(count) => Body::Affected(count),
            roomdb_sql::Output::Ddl => Body::Ddl,
        };
        Self { body }
    }

    /// The kind of the output.
    pub fn kind(&self) -> OutputKind {
        match &self.body {
            Body::Rows(_) => OutputKind::Rows,
            Body::Affected(_) => OutputKind::Affected,
            Body::Ddl => OutputKind::Ddl,
        }
    }

    /// The row set of a SELECT, or `None` for any other kind.
    pub fn rows(&self) -> Option<&ResultSet> {
        match &self.body {
            Body::Rows(rows) => Some(rows),
            _ => None,
        }
    }

    /// The row set of a SELECT, taken by value, or `None` for any other kind.
    pub fn into_rows(self) -> Option<ResultSet> {
        match self.body {
            Body::Rows(rows) => Some(rows),
            _ => None,
        }
    }

    /// The number of rows an INSERT, UPDATE or DELETE wrote or removed, or `None` for any other
    /// kind.
    pub fn affected(&self) -> Option<u64> {
        match &self.body {
            Body::Affected(count) => Some(*count),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
