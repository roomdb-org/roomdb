//! Binding of CREATE TABLE, CREATE INDEX, DROP TABLE and DROP INDEX. These are checked against the
//! catalog. The catalog itself is not changed here: that belongs to the transactional catalog.

use crate::ast::{Constraint, CreateIndex, CreateTable, DropIndex, DropTable, ForeignKey};
use crate::bind_expr::bind_expr;
use crate::bind_support::{lookup_table, resolve_columns, single_table_scope};
use crate::bind_types::{mismatch, require_boolean};
use crate::bound_constraint::BoundConstraint;
use crate::bound_create_index::BoundCreateIndex;
use crate::bound_create_table::BoundCreateTable;
use crate::bound_drop_index::BoundDropIndex;
use crate::bound_drop_table::BoundDropTable;
use crate::catalog::Catalog;
use crate::column::Column;
use crate::error::{Error, Result};
use crate::index::Index;
use crate::table::Table;

pub(crate) fn bind_create_table(
    create: &CreateTable,
    catalog: &dyn Catalog,
) -> Result<BoundCreateTable> {
    let already_exists = catalog.table(&create.name).is_some();
    if already_exists && !create.if_not_exists {
        return Err(Error::TableExists {
            name: create.name.clone(),
        });
    }

    let mut columns: Vec<Column> = Vec::with_capacity(create.columns.len());
    for definition in &create.columns {
        if columns.iter().any(|column| column.name == definition.name) {
            return Err(Error::DuplicateColumn {
                name: definition.name.clone(),
            });
        }
        columns.push(Column {
            name: definition.name.clone(),
            data_type: definition.data_type,
            nullable: true,
            primary_key: false,
        });
    }
    let mut table = Table {
        name: create.name.clone(),
        columns,
    };

    // Primary keys and NOT NULL change column flags. They are applied before the other
    // constraints, so a self-referencing foreign key sees the key.
    let mut primary_keys = 0;
    for constraint in &create.constraints {
        match constraint {
            Constraint::PrimaryKey { columns, .. } => {
                primary_keys += 1;
                if primary_keys > 1 {
                    return Err(Error::InvalidDefinition {
                        message: format!("table `{}` has more than one PRIMARY KEY", table.name),
                    });
                }
                for position in resolve_columns(&table, columns)? {
                    table.columns[position].primary_key = true;
                    table.columns[position].nullable = false;
                }
            }
            Constraint::NotNull { column, .. } => {
                let position = resolve_columns(&table, std::slice::from_ref(column))?[0];
                table.columns[position].nullable = false;
            }
            _ => {}
        }
    }

    let mut constraints = Vec::new();
    for constraint in &create.constraints {
        match constraint {
            Constraint::PrimaryKey { columns, .. } => {
                constraints.push(BoundConstraint::PrimaryKey(resolve_columns(
                    &table, columns,
                )?));
            }
            Constraint::Unique { columns, .. } => {
                constraints.push(BoundConstraint::Unique(resolve_columns(&table, columns)?));
            }
            Constraint::NotNull { .. } => {}
            Constraint::ForeignKey(foreign_key) => {
                constraints.push(bind_foreign_key(foreign_key, &table, catalog)?);
            }
            Constraint::Check { expr, .. } => {
                let scope = single_table_scope(&table)?;
                let bound = bind_expr(&scope, expr)?;
                require_boolean(&bound, "CHECK")?;
                constraints.push(BoundConstraint::Check(bound));
            }
        }
    }

    Ok(BoundCreateTable {
        table,
        constraints,
        already_exists,
    })
}

/// Binds a foreign key of the table being created. A self-reference is resolved against that
/// table, not the catalog.
fn bind_foreign_key(
    foreign_key: &ForeignKey,
    table: &Table,
    catalog: &dyn Catalog,
) -> Result<BoundConstraint> {
    let columns = resolve_columns(table, &foreign_key.columns)?;
    let parent = if foreign_key.ref_table == table.name {
        table.clone()
    } else {
        lookup_table(catalog, &foreign_key.ref_table)?
    };
    let ref_columns = if foreign_key.ref_columns.is_empty() {
        let key = parent.primary_key();
        if key.is_empty() {
            return Err(Error::InvalidDefinition {
                message: format!("table `{}` has no primary key to reference", parent.name),
            });
        }
        key
    } else {
        resolve_columns(&parent, &foreign_key.ref_columns)?
    };
    if columns.len() != ref_columns.len() {
        return Err(Error::InvalidDefinition {
            message: format!(
                "foreign key on `{}` lists {} columns but references {}",
                table.name,
                columns.len(),
                ref_columns.len()
            ),
        });
    }
    for (&child, &referenced) in columns.iter().zip(&ref_columns) {
        let child_type = table.columns[child].data_type;
        let parent_type = parent.columns[referenced].data_type;
        // Foreign key columns must have the same type. Widening does not apply here.
        if child_type != parent_type {
            return Err(mismatch(
                &format!("foreign key column `{}`", table.columns[child].name),
                parent_type,
                child_type,
            ));
        }
    }
    Ok(BoundConstraint::ForeignKey {
        columns,
        ref_table: parent.name,
        ref_columns,
        on_delete: foreign_key.on_delete,
        on_update: foreign_key.on_update,
    })
}

pub(crate) fn bind_create_index(
    create: &CreateIndex,
    catalog: &dyn Catalog,
) -> Result<BoundCreateIndex> {
    let table = lookup_table(catalog, &create.table)?;
    let already_exists = catalog.index(&create.name).is_some();
    if already_exists && !create.if_not_exists {
        return Err(Error::IndexExists {
            name: create.name.clone(),
        });
    }
    let columns = resolve_columns(&table, &create.columns)?;
    Ok(BoundCreateIndex {
        index: Index {
            name: create.name.clone(),
            table: table.name,
            columns: create.columns.clone(),
            unique: create.unique,
        },
        columns,
        already_exists,
    })
}

pub(crate) fn bind_drop_table(drop: &DropTable, catalog: &dyn Catalog) -> Result<BoundDropTable> {
    let exists = catalog.table(&drop.name).is_some();
    if !exists && !drop.if_exists {
        return Err(Error::UnknownTable {
            name: drop.name.clone(),
        });
    }
    Ok(BoundDropTable {
        name: drop.name.clone(),
        exists,
    })
}

pub(crate) fn bind_drop_index(drop: &DropIndex, catalog: &dyn Catalog) -> Result<BoundDropIndex> {
    let exists = catalog.index(&drop.name).is_some();
    if !exists && !drop.if_exists {
        return Err(Error::UnknownIndex {
            name: drop.name.clone(),
        });
    }
    Ok(BoundDropIndex {
        name: drop.name.clone(),
        exists,
    })
}
