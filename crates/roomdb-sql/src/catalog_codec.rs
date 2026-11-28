//! Byte layout of the catalog rows for tables and indexes.
//!
//! Every row starts with [`FORMAT_VERSION`] and a kind byte. Strings are a big-endian `u32` length
//! followed by UTF-8 bytes. Counts and ids are big-endian `u32`s. A table row ends with the names of
//! the indexes on the table, so dropping the table can find them with point reads only. Then come
//! its constraints, and the names of the tables whose foreign keys reference it.
//!
//! Decoding checks the version, the kind, the name against the key, and that no bytes are left
//! over. Any mismatch is a corrupt-row error. Version 1 rows had no ids, version 2 rows had no
//! constraints, and version 3 rows had no column defaults, so all three are refused, not read with
//! defaults.
//!
//! A column is its name, its type code and a flags byte. When the flags have the default bit set,
//! the column's DEFAULT value follows, in the literal encoding of a CHECK expression.

use crate::ast::DataType;
use crate::catalog_constraint_codec::{decode_constraint, encode_constraint};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_expr_codec::{decode_value, encode_value};
use crate::catalog_reader::CatalogReader;
use crate::column::Column;
use crate::index::Index;
use crate::stored_index::StoredIndex;
use crate::stored_table::StoredTable;
use crate::table::Table;

/// The first byte of every catalog row. A row with another version is refused.
///
/// Version 2 added the table and index ids that row keys are built from. Version 3 added the
/// constraints of a table and the tables that reference it. Version 4 added column defaults.
/// Version 1, 2 and 3 rows are refused.
pub(crate) const FORMAT_VERSION: u8 = 4;

const KIND_TABLE: u8 = 1;
const KIND_INDEX: u8 = 2;
const FLAG_NULLABLE: u8 = 0b01;
const FLAG_PRIMARY_KEY: u8 = 0b10;
const FLAG_DEFAULT: u8 = 0b100;

/// Encodes the row for `stored`, the table with its id, indexes, constraints and references.
pub(crate) fn encode_table_row(stored: &StoredTable) -> Vec<u8> {
    let table = &stored.table;
    let mut out = vec![FORMAT_VERSION, KIND_TABLE];
    put_string(&mut out, &table.name);
    out.extend_from_slice(&stored.id.to_be_bytes());
    put_count(&mut out, table.columns.len());
    for column in &table.columns {
        put_string(&mut out, &column.name);
        out.push(data_type_code(column.data_type));
        let mut flags = 0;
        if column.nullable {
            flags |= FLAG_NULLABLE;
        }
        if column.primary_key {
            flags |= FLAG_PRIMARY_KEY;
        }
        if column.default.is_some() {
            flags |= FLAG_DEFAULT;
        }
        out.push(flags);
        if let Some(default) = &column.default {
            encode_value(&mut out, default);
        }
    }
    put_count(&mut out, stored.index_names.len());
    for name in &stored.index_names {
        put_string(&mut out, name);
    }
    put_count(&mut out, stored.constraints.len());
    for constraint in &stored.constraints {
        encode_constraint(&mut out, constraint);
    }
    put_count(&mut out, stored.referenced_by.len());
    for name in &stored.referenced_by {
        put_string(&mut out, name);
    }
    out
}

/// Decodes the row stored under the key of table `name`.
pub(crate) fn decode_table_row(name: &str, bytes: &[u8]) -> CatalogResult<StoredTable> {
    let mut reader = CatalogReader::new(bytes);
    expect_header(&mut reader, KIND_TABLE)?;
    let stored_name = reader.string()?;
    if stored_name != name {
        return Err(CatalogError::corrupt(format!(
            "table row for `{name}` holds the name `{stored_name}`"
        )));
    }
    let id = reader.u32()?;
    let column_count = reader.count()?;
    let mut columns = Vec::new();
    for _ in 0..column_count {
        let column_name = reader.string()?;
        let data_type = data_type_from_code(reader.u8()?)?;
        let flags = reader.u8()?;
        if flags & !(FLAG_NULLABLE | FLAG_PRIMARY_KEY | FLAG_DEFAULT) != 0 {
            return Err(CatalogError::corrupt("column flags have unknown bits set"));
        }
        let default = if flags & FLAG_DEFAULT != 0 {
            let value = decode_value(&mut reader)?;
            // The binder stores no NULL default, and it converts each default to the column type.
            if value.is_null() || value.data_type() != data_type {
                return Err(CatalogError::corrupt(format!(
                    "column `{column_name}` has a default that does not fit its type"
                )));
            }
            Some(value)
        } else {
            None
        };
        columns.push(Column {
            name: column_name,
            data_type,
            nullable: flags & FLAG_NULLABLE != 0,
            primary_key: flags & FLAG_PRIMARY_KEY != 0,
            default,
        });
    }
    let index_count = reader.count()?;
    let mut index_names = Vec::new();
    for _ in 0..index_count {
        index_names.push(reader.string()?);
    }
    let constraint_count = reader.count()?;
    let mut constraints = Vec::new();
    for _ in 0..constraint_count {
        constraints.push(decode_constraint(&mut reader)?);
    }
    let reference_count = reader.count()?;
    let mut referenced_by = Vec::new();
    for _ in 0..reference_count {
        referenced_by.push(reader.string()?);
    }
    reader.finish()?;
    Ok(StoredTable {
        id,
        table: Table {
            name: stored_name,
            columns,
        },
        index_names,
        constraints,
        referenced_by,
    })
}

/// Encodes the row for `index` with id `id`.
pub(crate) fn encode_index_row(id: u32, index: &Index) -> Vec<u8> {
    let mut out = vec![FORMAT_VERSION, KIND_INDEX];
    put_string(&mut out, &index.name);
    out.extend_from_slice(&id.to_be_bytes());
    put_string(&mut out, &index.table);
    put_count(&mut out, index.columns.len());
    for column in &index.columns {
        put_string(&mut out, column);
    }
    out.push(u8::from(index.unique));
    out
}

/// Decodes the row stored under the key of index `name`.
pub(crate) fn decode_index_row(name: &str, bytes: &[u8]) -> CatalogResult<StoredIndex> {
    let mut reader = CatalogReader::new(bytes);
    expect_header(&mut reader, KIND_INDEX)?;
    let stored_name = reader.string()?;
    if stored_name != name {
        return Err(CatalogError::corrupt(format!(
            "index row for `{name}` holds the name `{stored_name}`"
        )));
    }
    let id = reader.u32()?;
    let table = reader.string()?;
    let column_count = reader.count()?;
    let mut columns = Vec::new();
    for _ in 0..column_count {
        columns.push(reader.string()?);
    }
    let unique = match reader.u8()? {
        0 => false,
        1 => true,
        _ => return Err(CatalogError::corrupt("index unique flag is not 0 or 1")),
    };
    reader.finish()?;
    Ok(StoredIndex {
        id,
        index: Index {
            name: stored_name,
            table,
            columns,
            unique,
        },
    })
}

fn expect_header(reader: &mut CatalogReader<'_>, kind: u8) -> CatalogResult<()> {
    let version = reader.u8()?;
    if version != FORMAT_VERSION {
        return Err(CatalogError::corrupt(format!(
            "catalog row has format version {version}, expected {FORMAT_VERSION}"
        )));
    }
    let found = reader.u8()?;
    if found != kind {
        return Err(CatalogError::corrupt(format!(
            "catalog row has kind {found}, expected {kind}"
        )));
    }
    Ok(())
}

/// The stored code of a column type. The match has no wildcard, so a new variant does not compile
/// until it has a code.
pub(crate) fn data_type_code(data_type: DataType) -> u8 {
    match data_type {
        DataType::Integer => 0,
        DataType::Real => 1,
        DataType::Text => 2,
        DataType::Blob => 3,
        DataType::Boolean => 4,
        DataType::Timestamp => 5,
        DataType::Null => 6,
    }
}

pub(crate) fn data_type_from_code(code: u8) -> CatalogResult<DataType> {
    Ok(match code {
        0 => DataType::Integer,
        1 => DataType::Real,
        2 => DataType::Text,
        3 => DataType::Blob,
        4 => DataType::Boolean,
        5 => DataType::Timestamp,
        6 => DataType::Null,
        _ => {
            return Err(CatalogError::corrupt(format!(
                "catalog row has unknown column type code {code}"
            )));
        }
    })
}

pub(crate) fn put_string(out: &mut Vec<u8>, value: &str) {
    put_count(out, value.len());
    out.extend_from_slice(value.as_bytes());
}

pub(crate) fn put_count(out: &mut Vec<u8>, count: usize) {
    // Names and column lists are bounded by the key and value limits of the tree, which are far
    // below u32::MAX, so the length always fits.
    let count = u32::try_from(count).expect("catalog counts fit in u32");
    out.extend_from_slice(&count.to_be_bytes());
}

#[cfg(test)]
#[path = "catalog_codec_tests.rs"]
mod tests;
