//! Binding of CREATE TABLE, CREATE INDEX, DROP TABLE and DROP INDEX. These are checked against the
//! catalog. The catalog itself is not changed here: that belongs to the transactional catalog.

use crate::ast::{
    Constraint, CreateIndex, CreateTable, DataType, DropIndex, DropTable, Expr, ForeignKey,
};
use crate::bind_expr::bind_expr;
use crate::bind_limit::has_column;
use crate::bind_support::{lookup_table, resolve_columns, single_table_scope, unsupported};
use crate::bind_types::{assignable, mismatch, require_boolean};
use crate::bound_constraint::BoundConstraint;
use crate::bound_create_index::BoundCreateIndex;
use crate::bound_create_table::BoundCreateTable;
use crate::bound_drop_index::BoundDropIndex;
use crate::bound_drop_table::BoundDropTable;
use crate::bound_foreign_key::BoundForeignKey;
use crate::catalog::Catalog;
use crate::catalog_expr_codec::{MAX_DEPTH, depth_of};
use crate::column::Column;
use crate::error::{Error, Result};
use crate::eval::eval;
use crate::foreign_key_lookup::same_columns;
use crate::index::Index;
use crate::table::Table;
use crate::value::Value;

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
            default: None,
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

    // Defaults come after NOT NULL and PRIMARY KEY, so a NULL default of a NOT NULL column is seen.
    for (position, definition) in create.columns.iter().enumerate() {
        if let Some(expr) = &definition.default {
            table.columns[position].default = bind_default(&table, position, expr)?;
        }
    }

    // UNIQUE constraints come before the foreign keys and CHECKs, so that a foreign key of this
    // table can reference one of its own unique keys. Each one is enforced by a unique index that
    // is created with the table.
    let mut constraints = Vec::new();
    let mut implicit_indexes: Vec<Index> = Vec::new();
    for constraint in &create.constraints {
        let Constraint::Unique { name, columns } = constraint else {
            continue;
        };
        let positions = resolve_columns(&table, columns)?;
        let index = implicit_index(&table, &positions, true);
        claim_index_name(catalog, already_exists, &index.name, &implicit_indexes)?;
        constraints.push(BoundConstraint::Unique {
            name: name.clone(),
            index: index.name.clone(),
            columns: positions,
        });
        implicit_indexes.push(index);
    }

    for constraint in &create.constraints {
        match constraint {
            Constraint::ForeignKey(foreign_key) => {
                let bound = bind_foreign_key(
                    foreign_key,
                    &table,
                    catalog,
                    &mut implicit_indexes,
                    already_exists,
                )?;
                constraints.push(BoundConstraint::ForeignKey(bound));
            }
            Constraint::Check { name, expr } => {
                let scope = single_table_scope(&table)?;
                let bound = bind_expr(&scope, expr)?;
                require_boolean(&bound, "CHECK")?;
                if depth_of(&bound) > MAX_DEPTH {
                    return Err(unsupported(&format!(
                        "CHECK expression nested more than {MAX_DEPTH} levels deep"
                    )));
                }
                constraints.push(BoundConstraint::Check {
                    name: name.clone(),
                    expr: bound,
                });
            }
            _ => {}
        }
    }

    Ok(BoundCreateTable {
        table,
        constraints,
        implicit_indexes,
        already_exists,
    })
}

/// Binds and folds the DEFAULT of column `position`. The expression must be a constant: it may not
/// read a column or hold an aggregate. Its type must be one that an INSERT could write to the
/// column, and the folded value is converted to the column type, so INTEGER widens to REAL. A NULL
/// default is stored as no default, and a NOT NULL column refuses it. An evaluation error, such as
/// overflow or division by zero, fails the definition.
fn bind_default(table: &Table, position: usize, expr: &Expr) -> Result<Option<Value>> {
    let column = &table.columns[position];
    let scope = single_table_scope(table)?;
    let bound = bind_expr(&scope, expr)?;
    if has_column(&bound) {
        return Err(unsupported(&format!(
            "DEFAULT of column `{}` that is not a constant",
            column.name
        )));
    }
    if !assignable(bound.data_type, column.data_type) {
        return Err(mismatch(
            &format!("DEFAULT of column `{}`", column.name),
            column.data_type,
            bound.data_type,
        ));
    }
    let value = eval(&bound, &[]).map_err(|error| Error::InvalidDefinition {
        message: format!("DEFAULT of column `{}`: {error}", column.name),
    })?;
    let value = match (column.data_type, value) {
        (_, Value::Null) => {
            if !column.nullable {
                return Err(Error::InvalidDefinition {
                    message: format!(
                        "column `{}` is NOT NULL and cannot have DEFAULT NULL",
                        column.name
                    ),
                });
            }
            return Ok(None);
        }
        (DataType::Real, Value::Integer(integer)) => Value::Real(integer as f64),
        (_, value) => value,
    };
    // The folded value is checked as well as the bound type, so a stored default always has a type
    // the column accepts.
    if !assignable(value.data_type(), column.data_type) {
        return Err(mismatch(
            &format!("DEFAULT of column `{}`", column.name),
            column.data_type,
            value.data_type(),
        ));
    }
    Ok(Some(value))
}

/// Binds a foreign key of the table being created. A self-reference is resolved against that
/// table, not the catalog, and may reference a unique constraint of the same statement.
///
/// The referenced columns must be the primary key of the parent, or the columns of one of its
/// unique indexes. The index that finds the referencing rows is an existing non-unique index on the
/// same columns from this statement when there is one, and otherwise a new one.
fn bind_foreign_key(
    foreign_key: &ForeignKey,
    table: &Table,
    catalog: &dyn Catalog,
    implicit_indexes: &mut Vec<Index>,
    already_exists: bool,
) -> Result<BoundForeignKey> {
    let columns = resolve_columns(table, &foreign_key.columns)?;
    let is_self = foreign_key.ref_table == table.name;
    let parent = if is_self {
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

    let ref_names: Vec<String> = ref_columns
        .iter()
        .map(|&p| parent.columns[p].name.clone())
        .collect();
    let is_key = same_columns(&ref_columns, &parent.primary_key())
        || if is_self {
            implicit_indexes
                .iter()
                .any(|index| is_unique_key(&ref_names, index))
        } else {
            catalog
                .indexes_on(&parent.name)
                .iter()
                .any(|index| is_unique_key(&ref_names, index))
        };
    if !is_key {
        return Err(Error::ReferencedKeyMissing {
            table: table.name.clone(),
            ref_table: parent.name.clone(),
            columns: ref_names,
        });
    }

    let child_names: Vec<String> = columns
        .iter()
        .map(|&p| table.columns[p].name.clone())
        .collect();
    let existing = implicit_indexes
        .iter()
        .find(|index| !index.unique && index.columns == child_names)
        .map(|index| index.name.clone());
    let index = match existing {
        Some(name) => name,
        None => {
            let index = implicit_index_named(&table.name, &child_names, "fkey", false);
            claim_index_name(catalog, already_exists, &index.name, implicit_indexes)?;
            let name = index.name.clone();
            implicit_indexes.push(index);
            name
        }
    };
    Ok(BoundForeignKey {
        name: foreign_key.name.clone(),
        columns,
        ref_table: parent.name,
        ref_columns,
        on_delete: foreign_key.on_delete,
        on_update: foreign_key.on_update,
        index,
    })
}

/// Whether a unique index has exactly the named columns.
fn is_unique_key(names: &[String], index: &Index) -> bool {
    index.unique && {
        let mut a: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut b: Vec<&str> = index.columns.iter().map(String::as_str).collect();
        a.sort_unstable();
        b.sort_unstable();
        a == b
    }
}

/// The index that a constraint on `positions` of `table` needs, named from the table and columns.
fn implicit_index(table: &Table, positions: &[usize], unique: bool) -> Index {
    let names: Vec<String> = positions
        .iter()
        .map(|&p| table.columns[p].name.clone())
        .collect();
    implicit_index_named(
        &table.name,
        &names,
        if unique { "key" } else { "fkey" },
        unique,
    )
}

fn implicit_index_named(table: &str, columns: &[String], suffix: &str, unique: bool) -> Index {
    Index {
        name: format!("{table}_{}_{suffix}", columns.join("_")),
        table: table.to_owned(),
        columns: columns.to_vec(),
        unique,
    }
}

/// Refuses a generated index name that the catalog or this statement already uses. A table that
/// already exists is not created again, so its names are not checked.
fn claim_index_name(
    catalog: &dyn Catalog,
    already_exists: bool,
    name: &str,
    implicit_indexes: &[Index],
) -> Result<()> {
    if already_exists {
        return Ok(());
    }
    if catalog.index(name).is_some() || implicit_indexes.iter().any(|index| index.name == name) {
        return Err(Error::IndexExists {
            name: name.to_owned(),
        });
    }
    Ok(())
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
