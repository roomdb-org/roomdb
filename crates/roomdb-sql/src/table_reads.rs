//! The reads of base tables that one statement makes, each along the access path the planner
//! chooses for it.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::access_path::{AccessPath, choose_access_path};
use crate::bound_expr::BoundExpr;
use crate::range_scan::read_path;
use crate::row_error::RowResult;
use crate::row_schema::RowSchema;
use crate::value::Value;

/// Reads base tables for one statement. Each read picks its access path from the conjuncts that
/// every returned row must still pass (see `access_path.rs`).
///
/// Tests can turn index use off, and can see the path and the number of rows of each read.
#[derive(Debug)]
pub(crate) struct TableReads {
    /// Whether a read may use a key range. When `false`, every read is a full scan.
    use_indexes: bool,
    /// Each read in order: the table, the path, and the number of rows read.
    #[cfg(test)]
    log: Vec<(String, AccessPath, usize)>,
}

impl TableReads {
    /// Reads that choose their access paths.
    pub(crate) fn new() -> Self {
        Self {
            use_indexes: true,
            #[cfg(test)]
            log: Vec::new(),
        }
    }

    /// Reads that always scan the whole table.
    #[cfg(test)]
    pub(crate) fn full_scans() -> Self {
        Self {
            use_indexes: false,
            log: Vec::new(),
        }
    }

    /// Each read so far: the table, the path, and the number of rows read.
    #[cfg(test)]
    pub(crate) fn log(&self) -> &[(String, AccessPath, usize)] {
        &self.log
    }

    /// The rows of `table`, read as relation `relation` of the statement, in primary key order. The
    /// rows returned include every row for which all of `conjuncts` are TRUE, and may include
    /// others: the caller still applies its whole filter.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownTable`](crate::Error::UnknownTable), storage errors, and `Corrupt` for a row
    /// or index entry that does not decode.
    pub(crate) fn read<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        txn: TxnId,
        table: &str,
        relation: usize,
        conjuncts: &[&BoundExpr],
    ) -> RowResult<Vec<Vec<Value>>> {
        let schema = RowSchema::load(tree, txn, table)?;
        let path = if self.use_indexes {
            choose_access_path(&schema, relation, conjuncts)
        } else {
            AccessPath::FullScan
        };
        let rows = read_path(tree, txn, &schema, &path)?;
        #[cfg(test)]
        self.log.push((table.to_owned(), path, rows.len()));
        Ok(rows)
    }
}
