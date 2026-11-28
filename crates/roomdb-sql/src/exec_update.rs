//! UPDATE: selects the matching rows, evaluates and checks the new rows, then writes them.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_update::BoundUpdate;
use crate::eval::eval;
use crate::exec_error::ExecResult;
use crate::exec_scan::{matching_rows, primary_key_of};
use crate::row_change::RowChange;
use crate::row_error::RowError;
use crate::row_ops::{delete_row, insert_row};
use crate::row_schema::RowSchema;
use crate::table_reads::TableReads;
use crate::value::Value;

/// Runs an UPDATE inside `txn` and returns the number of rows it updated. Each old and new row pair
/// is added to `changes`.
///
/// The matching rows are read first, using the table as the statement began. Each SET expression
/// is evaluated against the old row, so a SET never sees another SET of the same statement. Every
/// new row is checked for type and NOT NULL, and every expression is evaluated, before the first
/// write. A run-time error or a type or NOT NULL error therefore leaves nothing written.
///
/// The writes then run in two passes. First every matched row is deleted, with its index entries.
/// Then every new row is inserted, and the primary key and UNIQUE checks run against the rows that
/// remain. Once the last new row is in, the checks have seen the final state of the statement, so a
/// key that a matched row gives up is free for a new row, and a duplicate that survives the
/// statement is refused. Deleting first is what makes a shift in either direction work. With rows 1
/// and 2, `SET id = id + 1` ends with rows 2 and 3, and `SET id = id - 1` ends with rows 0 and 1.
/// Inserting first would refuse both.
///
/// A refused statement is rolled back by the executor (see [`crate::execute`]).
pub(crate) fn update<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    update: &BoundUpdate,
    changes: &mut Vec<RowChange>,
    reads: &mut TableReads,
) -> ExecResult<u64> {
    let table = &update.table;
    let schema = RowSchema::load(tree, txn, &table.name)?;
    let matched = matching_rows(tree, txn, table, update.filter.as_ref(), reads)?;

    let mut pairs: Vec<(Vec<Value>, Vec<Value>, Vec<Value>)> = Vec::with_capacity(matched.len());
    for old in &matched {
        let mut new_row = old.clone();
        for assignment in &update.assignments {
            new_row[assignment.column] = eval(&assignment.value, old)?;
        }
        pairs.push((
            primary_key_of(table, old),
            old.clone(),
            schema.checked_row(&new_row)?,
        ));
    }

    for (key, _, _) in &pairs {
        if !delete_row(tree, txn, &table.name, key)? {
            return Err(RowError::corrupt(format!(
                "a row of `{}` read by UPDATE is missing when removed",
                table.name
            ))
            .into());
        }
    }
    for (_, old, new) in &pairs {
        insert_row(tree, txn, &table.name, new)?;
        changes.push(RowChange {
            table: table.name.clone(),
            old: Some(old.clone()),
            new: Some(new.clone()),
        });
    }
    Ok(pairs.len() as u64)
}
