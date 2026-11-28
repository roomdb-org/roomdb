//! The reads of base tables that one statement makes, each along the access path the planner
//! chooses for it, and the predicates that filter those rows before a join.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::access_path::{AccessPath, choose_access_path};
use crate::bound_expr::BoundExpr;
use crate::eval::{eval, is_true};
use crate::exec_error::ExecResult;
use crate::range_scan::read_path;
use crate::row_error::RowResult;
use crate::row_schema::RowSchema;
use crate::value::Value;

/// Reads base tables for one statement. Each read picks its access path from the conjuncts that
/// every returned row must still pass (see `access_path.rs`).
///
/// The statement's constant folding and predicate pushdown (see `constant_fold.rs` and
/// `predicate_pushdown.rs`) are switched on here too, so one value carries every choice the
/// executor makes about how to read.
///
/// Tests can turn these choices off, and can see the path and the number of rows of each read.
#[derive(Debug)]
pub(crate) struct TableReads {
    /// Whether a read may use a key range. When `false`, every read is a full scan.
    use_indexes: bool,
    /// Whether the statement's constant subexpressions are folded before it runs.
    fold_constants: bool,
    /// Whether a conjunct that refers to one relation filters that relation's rows before a join.
    push_predicates: bool,
    /// Each read in order: the table, the path, and the number of rows read.
    #[cfg(test)]
    log: Vec<(String, AccessPath, usize)>,
    /// Each pushed filter in order: the table, the rows before it, and the rows after it.
    #[cfg(test)]
    pushed: Vec<(String, usize, usize)>,
}

impl TableReads {
    /// Reads that choose their access paths, with constant folding and predicate pushdown on.
    pub(crate) fn new() -> Self {
        Self {
            use_indexes: true,
            fold_constants: true,
            push_predicates: true,
            #[cfg(test)]
            log: Vec::new(),
            #[cfg(test)]
            pushed: Vec::new(),
        }
    }

    /// Reads that always scan the whole table.
    #[cfg(test)]
    pub(crate) fn full_scans() -> Self {
        Self {
            use_indexes: false,
            ..Self::new()
        }
    }

    /// Reads that choose their access paths, with constant folding and predicate pushdown off. This
    /// is the executor as it was before those two rewrites, so a test can compare the two.
    #[cfg(test)]
    pub(crate) fn unoptimized() -> Self {
        Self {
            fold_constants: false,
            push_predicates: false,
            ..Self::new()
        }
    }

    /// Whether the statement's constant subexpressions are folded before it runs.
    pub(crate) fn folds_constants(&self) -> bool {
        self.fold_constants
    }

    /// Whether single-relation conjuncts filter their relation's rows before a join.
    pub(crate) fn pushes_predicates(&self) -> bool {
        self.push_predicates
    }

    /// Each read so far: the table, the path, and the number of rows read.
    #[cfg(test)]
    pub(crate) fn log(&self) -> &[(String, AccessPath, usize)] {
        &self.log
    }

    /// Each pushed filter so far: the table, the rows before it, and the rows after it.
    #[cfg(test)]
    pub(crate) fn pushed(&self) -> &[(String, usize, usize)] {
        &self.pushed
    }

    /// The rows of `table`, read as relation `relation` of the statement, in primary key order. The
    /// rows returned include every row for which all of `conjuncts` are TRUE, and may include
    /// others: the caller still applies its whole filter. The caller passes no conjuncts when a WHERE
    /// or ON of the statement can fail (see `predicate_pushdown.rs`), so every row is read then.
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

    /// The rows of `table` that every one of `filters` keeps. Each filter is over the table's own
    /// row (relation 0), and is evaluated on each row in order, so the rows keep their order.
    ///
    /// # Errors
    ///
    /// The run-time errors of the filters. The caller only passes filters that cannot fail (see
    /// `can_fail.rs`), so none is raised in practice.
    pub(crate) fn filter_pushed(
        &mut self,
        #[cfg_attr(not(test), allow(unused_variables))] table: &str,
        rows: Vec<Vec<Value>>,
        filters: &[BoundExpr],
    ) -> ExecResult<Vec<Vec<Value>>> {
        #[cfg(test)]
        let before = rows.len();
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            let mut keep = true;
            for filter in filters {
                if !is_true(&eval(filter, &row)?) {
                    keep = false;
                    break;
                }
            }
            if keep {
                kept.push(row);
            }
        }
        #[cfg(test)]
        self.pushed.push((table.to_owned(), before, kept.len()));
        Ok(kept)
    }
}
