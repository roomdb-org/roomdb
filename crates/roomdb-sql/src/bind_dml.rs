//! Binding of INSERT, UPDATE and DELETE.

use std::collections::BTreeSet;

use crate::ast::{Delete, Insert, Update};
use crate::bind_expr::{bind_expr, bind_filter};
use crate::bind_support::{lookup_table, resolve_columns, single_table_scope};
use crate::bind_types::{assignable, mismatch};
use crate::bound_assignment::BoundAssignment;
use crate::bound_delete::BoundDelete;
use crate::bound_insert::BoundInsert;
use crate::bound_update::BoundUpdate;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::scope::Scope;

pub(crate) fn bind_insert(insert: &Insert, catalog: &dyn Catalog) -> Result<BoundInsert> {
    let table = lookup_table(catalog, &insert.table)?;
    let columns: Vec<usize> = if insert.columns.is_empty() {
        (0..table.columns.len()).collect()
    } else {
        resolve_columns(&table, &insert.columns)?
    };
    // A VALUES list has no row to read from, so a column reference inside it is unknown.
    let scope = Scope::default();
    let mut rows = Vec::with_capacity(insert.rows.len());
    for row in &insert.rows {
        if row.len() != columns.len() {
            return Err(Error::ArityMismatch {
                context: "INSERT".to_owned(),
                expected: columns.len(),
                found: row.len(),
            });
        }
        let mut bound_row = Vec::with_capacity(row.len());
        for (value, &column) in row.iter().zip(&columns) {
            let bound = bind_expr(&scope, value)?;
            let target = &table.columns[column];
            if !assignable(bound.data_type, target.data_type) {
                return Err(mismatch(
                    &format!("INSERT into column `{}`", target.name),
                    target.data_type,
                    bound.data_type,
                ));
            }
            bound_row.push(bound);
        }
        rows.push(bound_row);
    }
    Ok(BoundInsert {
        table,
        columns,
        rows,
    })
}

pub(crate) fn bind_update(update: &Update, catalog: &dyn Catalog) -> Result<BoundUpdate> {
    let table = lookup_table(catalog, &update.table)?;
    let scope = single_table_scope(&table)?;
    let mut seen = BTreeSet::new();
    let mut assignments = Vec::with_capacity(update.assignments.len());
    for assignment in &update.assignments {
        let column =
            table
                .column_index(&assignment.column)
                .ok_or_else(|| Error::UnknownColumn {
                    table: None,
                    name: assignment.column.clone(),
                })?;
        if !seen.insert(column) {
            return Err(Error::DuplicateColumn {
                name: assignment.column.clone(),
            });
        }
        let value = bind_expr(&scope, &assignment.value)?;
        let target = &table.columns[column];
        if !assignable(value.data_type, target.data_type) {
            return Err(mismatch(
                &format!("UPDATE of column `{}`", target.name),
                target.data_type,
                value.data_type,
            ));
        }
        assignments.push(BoundAssignment { column, value });
    }
    let filter = bind_filter(&scope, update.filter.as_ref())?;
    Ok(BoundUpdate {
        table,
        assignments,
        filter,
    })
}

pub(crate) fn bind_delete(delete: &Delete, catalog: &dyn Catalog) -> Result<BoundDelete> {
    let table = lookup_table(catalog, &delete.table)?;
    let scope = single_table_scope(&table)?;
    let filter = bind_filter(&scope, delete.filter.as_ref())?;
    Ok(BoundDelete { table, filter })
}
