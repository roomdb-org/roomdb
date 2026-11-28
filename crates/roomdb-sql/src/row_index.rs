//! An index resolved against its table, and the layout of its entries.
//!
//! An index entry has one of two layouts, chosen by [`RowIndex::enforces_unique_for`] from the
//! row's indexed values:
//!
//! - **Unique, no NULL.** For a UNIQUE index whose indexed values are all non-NULL, the key is the
//!   index id (u32 BE) followed by the encoded indexed values, with no primary key. The value is the
//!   encoded primary key. The unique value is the key, so two rows with one value write one key. The
//!   write-conflict rules of the tree then refuse the second writer at every isolation level.
//! - **Otherwise.** The key is the index id, the encoded indexed values, then the encoded primary
//!   key, and the value is empty. A NULL indexed value is encoded as the NULL marker, so such rows
//!   sort first and each row keeps a distinct key. A non-unique index always uses this layout.
//!
//! The two layouts never share a key prefix. Each encoding is self-delimiting, a NULL is `0x00`, and
//! a non-NULL value starts with `0x01`. So a key with a NULL and a key without one diverge at the
//! first NULL, and neither is a prefix of the other.

use crate::ast::DataType;
use crate::column::Column;
use crate::key_codec::encode_key_values;
use crate::key_space::id_prefix;
use crate::row_error::{RowError, RowResult};
use crate::stored_index::StoredIndex;
use crate::table::Table;
use crate::value::Value;

/// An index resolved against its table: the column positions and types it covers.
///
/// See the module docs for the two entry layouts.
#[derive(Debug, Clone)]
pub(crate) struct RowIndex {
    /// The index id.
    pub(crate) id: u32,
    /// The index name.
    pub(crate) name: String,
    /// Whether the index enforces uniqueness.
    pub(crate) unique: bool,
    /// The indexed columns, in index order.
    pub(crate) columns: Vec<Column>,
    /// The positions of the indexed columns in the table.
    pub(crate) positions: Vec<usize>,
}

impl RowIndex {
    /// Resolves a stored index against its table.
    ///
    /// # Errors
    ///
    /// `Corrupt` when an indexed column is not a column of the table.
    pub(crate) fn new(stored: StoredIndex, table: &Table) -> RowResult<Self> {
        let mut columns = Vec::with_capacity(stored.index.columns.len());
        let mut positions = Vec::with_capacity(stored.index.columns.len());
        for name in &stored.index.columns {
            let position = table.column_index(name).ok_or_else(|| {
                RowError::corrupt(format!(
                    "index `{}` covers column `{name}`, which table `{}` lacks",
                    stored.index.name, table.name
                ))
            })?;
            positions.push(position);
            columns.push(table.columns[position].clone());
        }
        Ok(Self {
            id: stored.id,
            name: stored.index.name,
            unique: stored.index.unique,
            columns,
            positions,
        })
    }

    /// The column types of the index, in index order.
    pub(crate) fn key_types(&self) -> Vec<DataType> {
        self.columns.iter().map(|column| column.data_type).collect()
    }

    /// The indexed values of a full row, in index order.
    pub(crate) fn values_of(&self, row: &[Value]) -> Vec<Value> {
        self.positions.iter().map(|&p| row[p].clone()).collect()
    }

    /// The key prefix of the entries whose indexed values start with `values`: the id, then the
    /// encoded values. For a unique value that is the whole unique key.
    pub(crate) fn prefix(&self, values: &[Value]) -> Vec<u8> {
        let mut key = id_prefix(self.id);
        key.extend(encode_key_values(values));
        key
    }

    /// The key and value of the entry of a row with primary key `pk_bytes`, where `pk_bytes` is the
    /// encoded primary key. The layout follows [`RowIndex::enforces_unique_for`] on the row's values.
    pub(crate) fn entry(&self, row: &[Value], pk_bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let values = self.values_of(row);
        if self.enforces_unique_for(&values) {
            (self.prefix(&values), pk_bytes.to_vec())
        } else {
            let mut key = self.prefix(&values);
            key.extend_from_slice(pk_bytes);
            (key, Vec::new())
        }
    }

    /// The encoded primary key of an entry, read from its layout. `values` are the decoded indexed
    /// values, `tail` is the key after the encoded values, and `value` is the entry's value.
    ///
    /// # Errors
    ///
    /// `Corrupt` when the parts do not match the layout the values select.
    pub(crate) fn pk_of_entry(
        &self,
        values: &[Value],
        tail: &[u8],
        value: &[u8],
    ) -> RowResult<Vec<u8>> {
        if self.enforces_unique_for(values) {
            if !tail.is_empty() || value.is_empty() {
                return Err(RowError::corrupt(format!(
                    "unique index `{}` has an entry whose key or value does not match its layout",
                    self.name
                )));
            }
            Ok(value.to_vec())
        } else {
            if !value.is_empty() || tail.is_empty() {
                return Err(RowError::corrupt(format!(
                    "index `{}` has an entry without a primary key in its key",
                    self.name
                )));
            }
            Ok(tail.to_vec())
        }
    }

    /// Whether uniqueness applies to these values: the index is unique and no value is NULL. Such
    /// values use the unique layout, so the key of the entry is the value alone.
    pub(crate) fn enforces_unique_for(&self, values: &[Value]) -> bool {
        self.unique && values.iter().all(|value| !value.is_null())
    }

    /// The encoded bound of a scan over the first values of the index. A bound may name fewer
    /// values than the index has columns, and it may hold NULL, which sorts first.
    pub(crate) fn bound_key(&self, table: &str, values: &[Value]) -> RowResult<Vec<u8>> {
        if values.len() > self.columns.len() {
            return Err(crate::error::Error::ArityMismatch {
                context: format!("a bound on index `{}`", self.name),
                expected: self.columns.len(),
                found: values.len(),
            }
            .into());
        }
        let mut typed = Vec::with_capacity(values.len());
        for (column, value) in self.columns.iter().zip(values) {
            typed.push(crate::column_value::coerce_typed(
                table,
                column,
                value.clone(),
            )?);
        }
        Ok(self.prefix(&typed))
    }
}

#[cfg(test)]
#[path = "row_index_tests.rs"]
mod tests;
