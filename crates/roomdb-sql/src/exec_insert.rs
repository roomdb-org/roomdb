//! INSERT: evaluates and checks every row, then writes them in order.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_insert::BoundInsert;
use crate::eval::eval;
use crate::exec_error::ExecResult;
use crate::row_change::RowChange;
use crate::row_ops::insert_row;
use crate::row_schema::RowSchema;
use crate::value::Value;

/// Runs an INSERT inside `txn` and returns the number of rows written. Each row written is added to
/// `changes`.
///
/// Every value expression is evaluated, and every full row is checked for type and NOT NULL, before
/// the first write. A column that the statement does not name gets its DEFAULT, or NULL when it
/// has none. A run-time error or a type or NOT NULL error therefore leaves nothing written. A duplicate key or a unique value can
/// still stop the statement after earlier rows are written. The executor then rolls those rows
/// back (see [`crate::execute`]), so a multi-row INSERT is all or nothing. A duplicate within the
/// statement is refused the same way as a duplicate of an existing row.
pub(crate) fn insert<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    insert: &BoundInsert,
    changes: &mut Vec<RowChange>,
) -> ExecResult<u64> {
    let name = &insert.table.name;
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(insert.rows.len());
    for exprs in &insert.rows {
        let mut row: Vec<Value> = insert
            .table
            .columns
            .iter()
            .map(|column| column.default.clone().unwrap_or(Value::Null))
            .collect();
        for (expr, &column) in exprs.iter().zip(&insert.columns) {
            row[column] = eval(expr, &[])?;
        }
        rows.push(row);
    }

    let schema = RowSchema::load(tree, txn, name)?;
    let mut typed: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    for row in &rows {
        typed.push(schema.checked_row(row)?);
    }

    for row in typed {
        insert_row(tree, txn, name, &row)?;
        changes.push(RowChange {
            table: name.clone(),
            old: None,
            new: Some(row),
        });
    }
    Ok(rows.len() as u64)
}
