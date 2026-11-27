//! UPDATE: selects the matching rows and evaluates the new rows, then writes them.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_update::BoundUpdate;
use crate::eval::eval;
use crate::exec_error::ExecResult;
use crate::exec_scan::{matching_rows, primary_key_of};
use crate::row_error::RowError;
use crate::row_ops::update_row;
use crate::row_schema::RowSchema;
use crate::value::Value;

/// Runs an UPDATE inside `txn` and returns the number of rows it updated.
///
/// The matching rows are read first, using the table as the statement began. Each SET expression
/// is evaluated against the old row, so a SET never sees another SET of the same statement. Every
/// new row is checked for type and NOT NULL, and every expression is evaluated, before the first
/// write. A run-time error or a type or NOT NULL error therefore leaves nothing written.
///
/// Rows are then written one at a time. A new primary key or unique value that another row holds
/// at that moment fails the statement, and the rows written before it stay written, so the caller
/// must roll back after an error.
pub(crate) fn update<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    update: &BoundUpdate,
) -> ExecResult<u64> {
    let table = &update.table;
    let schema = RowSchema::load(tree, txn, &table.name)?;
    let matched = matching_rows(tree, txn, table, update.filter.as_ref())?;

    let mut changes: Vec<(Vec<Value>, Vec<Value>)> = Vec::with_capacity(matched.len());
    for old in &matched {
        let mut new_row = old.clone();
        for assignment in &update.assignments {
            new_row[assignment.column] = eval(&assignment.value, old)?;
        }
        changes.push((primary_key_of(table, old), schema.checked_row(&new_row)?));
    }

    for (key, row) in &changes {
        if !update_row(tree, txn, &table.name, key, row)? {
            return Err(RowError::corrupt(format!(
                "a row of `{}` read by UPDATE is missing when written",
                table.name
            ))
            .into());
        }
    }
    Ok(changes.len() as u64)
}
