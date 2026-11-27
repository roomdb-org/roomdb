//! A table as the row layer sees it: its id, its columns split into key and non-key, and its indexes.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::ast::DataType;
use crate::bound_constraint::BoundConstraint;
use crate::catalog_ops::{load_index, load_table};
use crate::column::Column;
use crate::column_value::{check_not_null, coerce_typed, storable};
use crate::error::Error;
use crate::key_codec::{decode_key_values, encode_key_values};
use crate::key_space::id_prefix;
use crate::row_codec::{decode_row_value, encode_row_value};
use crate::row_error::{RowError, RowResult};
use crate::row_index::RowIndex;
use crate::table::Table;
use crate::value::Value;

/// The row layer's view of one table, read in one transaction.
///
/// A row key is the table id followed by the encoded primary key. The row's value holds the
/// non-key columns. So the primary key is read from the key, and the row is rebuilt from both.
#[derive(Debug, Clone)]
pub(crate) struct RowSchema {
    /// The table id.
    pub(crate) id: u32,
    /// The table definition.
    pub(crate) table: Table,
    /// The positions of the primary key columns, in key order.
    pub(crate) pk: Vec<usize>,
    /// The positions of the other columns, in column order.
    pub(crate) non_key: Vec<usize>,
    /// The indexes on the table, in creation order.
    pub(crate) indexes: Vec<RowIndex>,
    /// The UNIQUE, FOREIGN KEY and CHECK constraints of the table, in declaration order.
    pub(crate) constraints: Vec<BoundConstraint>,
    /// The tables whose foreign keys reference this table, including this table when it references
    /// itself.
    pub(crate) referenced_by: Vec<String>,
}

impl RowSchema {
    /// Reads the table `name` and its indexes as `txn` sees them.
    ///
    /// # Errors
    ///
    /// - [`Error::UnknownTable`] when the table does not exist.
    /// - [`Error::Unsupported`] for a table with no PRIMARY KEY (the row layer has no hidden row id
    ///   yet), or with a column of a type the row layer cannot store.
    /// - `Corrupt` when an index the table lists has no row, or does not match the table.
    pub(crate) fn load<V: Vfs>(tree: &mut BTree<V>, txn: TxnId, name: &str) -> RowResult<Self> {
        let Some(stored) = load_table(tree, txn, name)? else {
            return Err(Error::UnknownTable {
                name: name.to_owned(),
            }
            .into());
        };
        let table = stored.table;
        let pk = table.primary_key();
        if pk.is_empty() {
            return Err(Error::Unsupported {
                construct: format!("a table without a PRIMARY KEY (`{name}`)"),
            }
            .into());
        }
        for column in &table.columns {
            storable(&table.name, column)?;
        }
        let non_key = (0..table.columns.len())
            .filter(|position| !pk.contains(position))
            .collect();
        let mut indexes = Vec::with_capacity(stored.index_names.len());
        for index_name in &stored.index_names {
            let Some(index) = load_index(tree, txn, index_name)? else {
                return Err(RowError::corrupt(format!(
                    "table `{name}` lists index `{index_name}`, which has no row"
                )));
            };
            indexes.push(RowIndex::new(index, &table)?);
        }
        Ok(Self {
            id: stored.id,
            table,
            pk,
            non_key,
            indexes,
            constraints: stored.constraints,
            referenced_by: stored.referenced_by,
        })
    }

    /// The table name.
    pub(crate) fn name(&self) -> &str {
        &self.table.name
    }

    /// The index of this name on the table.
    pub(crate) fn index(&self, name: &str) -> Option<&RowIndex> {
        self.indexes.iter().find(|index| index.name == name)
    }

    /// The column types of the primary key, in key order.
    pub(crate) fn pk_types(&self) -> Vec<DataType> {
        self.pk
            .iter()
            .map(|&p| self.table.columns[p].data_type)
            .collect()
    }

    /// The non-key columns, in column order.
    pub(crate) fn non_key_columns(&self) -> Vec<Column> {
        self.non_key
            .iter()
            .map(|&p| self.table.columns[p].clone())
            .collect()
    }

    /// Checks the number of values and converts each to its column's type. NULL is allowed here;
    /// see [`RowSchema::checked_row`].
    ///
    /// # Errors
    ///
    /// [`Error::ArityMismatch`] when the count differs from the table's columns, and the errors of
    /// [`crate::column_value::coerce_typed`].
    pub(crate) fn typed_row(&self, values: &[Value]) -> RowResult<Vec<Value>> {
        if values.len() != self.table.columns.len() {
            return Err(Error::ArityMismatch {
                context: format!("a row of `{}`", self.table.name),
                expected: self.table.columns.len(),
                found: values.len(),
            }
            .into());
        }
        self.table
            .columns
            .iter()
            .zip(values)
            .map(|(column, value)| coerce_typed(&self.table.name, column, value.clone()))
            .collect()
    }

    /// A full row ready to write: converted to column types and checked for NOT NULL.
    pub(crate) fn checked_row(&self, values: &[Value]) -> RowResult<Vec<Value>> {
        let row = self.typed_row(values)?;
        for (column, value) in self.table.columns.iter().zip(&row) {
            check_not_null(&self.table.name, column, value)?;
        }
        Ok(row)
    }

    /// The primary key values of a full row, in key order.
    pub(crate) fn key_values(&self, row: &[Value]) -> Vec<Value> {
        self.pk.iter().map(|&p| row[p].clone()).collect()
    }

    /// Checks and converts the values of a primary key given as arguments, in key order. NULL is
    /// allowed: a lookup with a NULL key finds nothing.
    pub(crate) fn typed_key(&self, values: &[Value]) -> RowResult<Vec<Value>> {
        if values.len() != self.pk.len() {
            return Err(Error::ArityMismatch {
                context: format!("the primary key of `{}`", self.table.name),
                expected: self.pk.len(),
                found: values.len(),
            }
            .into());
        }
        self.pk
            .iter()
            .zip(values)
            .map(|(&p, value)| {
                coerce_typed(&self.table.name, &self.table.columns[p], value.clone())
            })
            .collect()
    }

    /// The encoded primary key of the given key values.
    pub(crate) fn encode_pk(&self, values: &[Value]) -> Vec<u8> {
        encode_key_values(values)
    }

    /// The row key: the table id, then the encoded primary key.
    pub(crate) fn row_key(&self, pk_bytes: &[u8]) -> Vec<u8> {
        let mut key = id_prefix(self.id);
        key.extend_from_slice(pk_bytes);
        key
    }

    /// The value of a row: its non-key columns.
    pub(crate) fn encode_non_key(&self, row: &[Value]) -> Vec<u8> {
        let values: Vec<Value> = self.non_key.iter().map(|&p| row[p].clone()).collect();
        encode_row_value(&values)
    }

    /// Rebuilds a full row from a stored row key's primary key bytes and the stored value.
    ///
    /// # Errors
    ///
    /// `Corrupt` when the key does not decode to exactly the primary key, when a primary key part
    /// is NULL or NaN, or when the value does not decode (see [`decode_row_value`]).
    pub(crate) fn materialize(&self, pk_bytes: &[u8], value: &[u8]) -> RowResult<Vec<Value>> {
        let (pk_values, used) = decode_key_values(&self.pk_types(), pk_bytes).ok_or_else(|| {
            RowError::corrupt(format!("key of `{}` does not decode", self.name()))
        })?;
        if used != pk_bytes.len() {
            return Err(RowError::corrupt(format!(
                "key of `{}` has bytes after its primary key",
                self.name()
            )));
        }
        let non_key_values = decode_row_value(&self.non_key_columns(), value)?;
        let mut row = vec![Value::Null; self.table.columns.len()];
        for (&position, value) in self.pk.iter().zip(pk_values) {
            if value.is_null() || matches!(value, Value::Real(r) if r.is_nan()) {
                return Err(RowError::corrupt(format!(
                    "primary key of `{}` holds NULL or NaN",
                    self.name()
                )));
            }
            row[position] = value;
        }
        for (&position, value) in self.non_key.iter().zip(non_key_values) {
            row[position] = value;
        }
        Ok(row)
    }
}

#[cfg(test)]
#[path = "row_schema_tests.rs"]
mod tests;
