//! Helpers shared by the binder: catalog lookups, column lookups, and the refusal error.

use std::collections::BTreeSet;

use crate::bound_relation::BoundRelation;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::scope::Scope;
use crate::table::Table;

/// The error for a construct the executor does not support yet.
pub(crate) fn unsupported(construct: &str) -> Error {
    Error::Unsupported {
        construct: construct.to_owned(),
    }
}

/// The table with this exact name.
pub(crate) fn lookup_table(catalog: &dyn Catalog, name: &str) -> Result<Table> {
    catalog.table(name).ok_or_else(|| Error::UnknownTable {
        name: name.to_owned(),
    })
}

/// The position of an unqualified column in a table.
pub(crate) fn column_position(table: &Table, name: &str) -> Result<usize> {
    table
        .column_index(name)
        .ok_or_else(|| Error::UnknownColumn {
            table: None,
            name: name.to_owned(),
        })
}

/// The positions of a list of columns in a table. A name given twice is an error.
pub(crate) fn resolve_columns(table: &Table, names: &[String]) -> Result<Vec<usize>> {
    let mut seen = BTreeSet::new();
    names
        .iter()
        .map(|name| {
            let position = column_position(table, name)?;
            if !seen.insert(position) {
                return Err(Error::DuplicateColumn { name: name.clone() });
            }
            Ok(position)
        })
        .collect()
}

/// A scope holding one table under its own name, for statements that touch one table.
pub(crate) fn single_table_scope(table: &Table) -> Result<Scope> {
    let mut scope = Scope::default();
    scope.push(BoundRelation {
        qualifier: table.name.clone(),
        table: table.clone(),
    })?;
    Ok(scope)
}
