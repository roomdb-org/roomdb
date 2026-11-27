//! The savepoints open in a session's transaction, oldest first.

use roomdb_storage::StatementMark;

/// The savepoints open in one transaction. Each keeps the mark it was taken at. The stack is
/// emptied when the transaction ends, so it is never used outside a transaction.
#[derive(Debug, Default)]
pub(crate) struct SavepointStack {
    entries: Vec<(String, StatementMark)>,
}

impl SavepointStack {
    /// Adds a savepoint on top of the stack.
    pub(crate) fn push(&mut self, name: String, mark: StatementMark) {
        self.entries.push((name, mark));
    }

    /// The position of the newest savepoint named `name`, if one is open. A name taken twice
    /// resolves to the newer one, as in SQL.
    pub(crate) fn newest(&self, name: &str) -> Option<usize> {
        self.entries
            .iter()
            .rposition(|(entry, _)| entry.as_str() == name)
    }

    /// The mark of the savepoint at `index`.
    pub(crate) fn mark(&self, index: usize) -> StatementMark {
        self.entries[index].1
    }

    /// Drops the savepoint at `index` and every savepoint taken after it.
    pub(crate) fn release_from(&mut self, index: usize) {
        self.entries.truncate(index);
    }

    /// Drops every savepoint taken after the one at `index`. The savepoint at `index` stays open.
    pub(crate) fn keep_through(&mut self, index: usize) {
        self.entries.truncate(index + 1);
    }

    /// Drops every savepoint.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}
