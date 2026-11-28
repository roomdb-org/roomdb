//! The rows a write statement acts on. They are read, and filtered by WHERE, before the statement
//! writes anything, so every WHERE is evaluated against the table as the statement began.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::access_path::conjuncts;
use crate::bound_expr::BoundExpr;
use crate::can_fail::none_can_fail;
use crate::eval::{eval, is_true};
use crate::exec_error::ExecResult;
use crate::table::Table;
use crate::table_reads::TableReads;
use crate::value::Value;

/// The rows of `table` that `filter` keeps, in primary key order. No filter keeps every row.
///
/// The table is read along the access path the conjuncts of `filter` allow (see `access_path.rs`),
/// unless `filter` can fail, in which case every row is read. `filter` is then evaluated on every
/// row read.
pub(crate) fn matching_rows<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &Table,
    filter: Option<&BoundExpr>,
    reads: &mut TableReads,
) -> ExecResult<Vec<Vec<Value>>> {
    // Key narrowing needs the WHERE to be unable to fail (see `predicate_pushdown.rs`).
    let narrowing = if none_can_fail(filter) {
        conjuncts(filter)
    } else {
        Vec::new()
    };
    let rows = reads.read(tree, txn, &table.name, 0, &narrowing)?;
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
