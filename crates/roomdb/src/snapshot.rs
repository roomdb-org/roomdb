use crate::lock;
use crate::sql_error::SqlError;
use crate::sql_script;
use crate::user_key::stored_key;
use crate::{Output, ResultSet};
use roomdb_common::{Result, Vfs};
use roomdb_sql::ast::Statement;
use roomdb_storage::BTree;
use roomdb_storage::TxnId;
use std::sync::{Arc, Mutex};

/// A read-only snapshot. It has no key-value write methods, and its SQL methods run only SELECT:
/// a script with a statement that writes is refused before any of it runs.
pub struct Snapshot<V: Vfs> {
    pub(crate) tree: Arc<Mutex<BTree<V>>>,
    pub(crate) id: TxnId,
    pub(crate) finished: bool,
}

impl<V: Vfs> std::fmt::Debug for Snapshot<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<V: Vfs> Snapshot<V> {
    /// Returns the value `key` had when the snapshot began.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        lock(&self.tree).get(self.id, &stored_key(key))
    }

    /// Streams the value `key` had when the snapshot began to `visit`, one chunk at a time. Returns
    /// whether the key had a value. The chunks are those of [`Snapshot::get`]'s value, in order. If
    /// `visit` returns an error, the stream stops and that error is returned. `visit` runs while the
    /// database is locked, so it must not call into the same database.
    pub fn get_chunks(&self, key: &[u8], visit: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        lock(&self.tree).get_chunks(self.id, &stored_key(key), visit)
    }

    /// Runs a script of SELECT statements against the data and the schema committed when the
    /// snapshot began, and returns one output per statement. The script stops at the first
    /// statement that fails.
    ///
    /// # Errors
    ///
    /// A [`SqlError`]. A statement that writes is refused with [`crate::SqlErrorKind::ReadOnly`],
    /// and transaction control with [`crate::SqlErrorKind::TransactionControl`], before any
    /// statement of the script runs.
    pub fn execute(&self, sql: &str) -> std::result::Result<Vec<Output>, SqlError> {
        let statements = sql_script::parse(sql)?;
        self.run_read_only(&statements)
    }

    /// Runs exactly one SELECT against the data committed when the snapshot began, and returns
    /// its rows.
    ///
    /// # Errors
    ///
    /// [`crate::SqlErrorKind::NotAQuery`] for anything but one SELECT, and otherwise as
    /// [`Snapshot::execute`].
    pub fn query(&self, sql: &str) -> std::result::Result<ResultSet, SqlError> {
        let statements = sql_script::parse(sql)?;
        sql_script::check_query(&statements)?;
        Ok(sql_script::into_rows(self.run_read_only(&statements)?))
    }

    /// Checks that a parsed script only reads, then runs it in this snapshot.
    pub(crate) fn run_read_only(
        &self,
        statements: &[Statement],
    ) -> std::result::Result<Vec<Output>, SqlError> {
        sql_script::check_read_only(statements)?;
        sql_script::run(&mut lock(&self.tree), self.id, statements)
    }

    /// Ends the snapshot. Dropping it has the same effect.
    pub fn end(mut self) -> Result<()> {
        self.finished = true;
        lock(&self.tree).commit(self.id)
    }
}

impl<V: Vfs> Drop for Snapshot<V> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = lock(&self.tree).commit(self.id);
        }
    }
}
