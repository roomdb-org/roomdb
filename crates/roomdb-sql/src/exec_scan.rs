//! The rows a write statement acts on. They are read, and filtered by WHERE, before the statement
//! writes anything, so every WHERE is evaluated against the table as the statement began.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_expr::BoundExpr;
use crate::eval::{eval, is_true};
use crate::exec_error::ExecResult;
use crate::row_ops::scan_table;
use crate::table::Table;
use crate::value::Value;

/// The rows of `table` that `filter` keeps, in primary key order. No filter keeps every row.
pub(crate) fn matching_rows<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &Table,
    filter: Option<&BoundExpr>,
) -> ExecResult<Vec<Vec<Value>>> {
    let rows = scan_table(tree, txn, &table.name)?;
    let mut matched = Vec::new();
    for row in rows {
        let keep = match filter {
            None => true,
            Some(filter) => is_true(&eval(filter, &row)?),
        };
        if keep {
            matched.push(row);
        }
    }
    Ok(matched)
}

/// The primary key values of a full row of `table`, in key order.
pub(crate) fn primary_key_of(table: &Table, row: &[Value]) -> Vec<Value> {
    table
        .primary_key()
        .into_iter()
        .map(|position| row[position].clone())
        .collect()
}
