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
/// An entry key is the index id, the encoded indexed values in index column order, then the encoded
/// primary key. The entry's value is empty. A NULL indexed value is encoded like any other value, as
/// the NULL marker, so rows with NULL are in the index and sort first.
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
    /// encoded values.
    pub(crate) fn prefix(&self, values: &[Value]) -> Vec<u8> {
        let mut key = id_prefix(self.id);
        key.extend(encode_key_values(values));
        key
    }

    /// The entry key of a row with primary key `pk_bytes`, where `pk_bytes` is the encoded primary
    /// key.
    pub(crate) fn entry_key(&self, row: &[Value], pk_bytes: &[u8]) -> Vec<u8> {
        let mut key = self.prefix(&self.values_of(row));
        key.extend_from_slice(pk_bytes);
        key
    }

    /// Whether uniqueness applies to these values: the index is unique and no value is NULL.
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
