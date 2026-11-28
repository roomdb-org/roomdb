//! DELETE: selects the matching rows, then removes them.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_delete::BoundDelete;
use crate::exec_error::ExecResult;
use crate::exec_scan::{matching_rows, primary_key_of};
use crate::row_change::RowChange;
use crate::row_error::RowError;
use crate::row_ops::delete_row;
use crate::table_reads::TableReads;

/// Runs a DELETE inside `txn` and returns the number of rows it removed. Each removed row is added to
/// `changes`.
///
/// The matching rows are read first, using the table as the statement began, and WHERE is evaluated
/// for every row before the first delete. A run-time error in WHERE therefore leaves nothing
/// written. A storage conflict can still stop the statement after some rows are removed. The
/// executor then rolls those removals back (see [`crate::execute`]).
pub(crate) fn delete<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    delete: &BoundDelete,
    changes: &mut Vec<RowChange>,
    reads: &mut TableReads,
) -> ExecResult<u64> {
    let table = &delete.table;
    let matched = matching_rows(tree, txn, table, delete.filter.as_ref(), reads)?;

    for row in &matched {
        let key = primary_key_of(table, row);
        if !delete_row(tree, txn, &table.name, &key)? {
            return Err(RowError::corrupt(format!(
                "a row of `{}` read by DELETE is missing when removed",
                table.name
            ))
            .into());
        }
        changes.push(RowChange {
            table: table.name.clone(),
            old: Some(row.clone()),
            new: None,
        });
    }
    Ok(matched.len() as u64)
}
