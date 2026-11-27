//! Byte layout of the catalog rows for tables and indexes.
//!
//! Every row starts with [`FORMAT_VERSION`] and a kind byte. Strings are a big-endian `u32` length
//! followed by UTF-8 bytes. Counts are big-endian `u32`s. A table row ends with the names of the
//! indexes on the table, so dropping the table can find them with point reads only.
//!
//! Decoding checks the version, the kind, the name against the key, and that no bytes are left
//! over. Any mismatch is a corrupt-row error.

use crate::ast::DataType;
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_reader::CatalogReader;
use crate::column::Column;
use crate::index::Index;
use crate::table::Table;

/// The first byte of every catalog row. A row with another version is refused.
pub(crate) const FORMAT_VERSION: u8 = 1;

const KIND_TABLE: u8 = 1;
const KIND_INDEX: u8 = 2;
const FLAG_NULLABLE: u8 = 0b01;
const FLAG_PRIMARY_KEY: u8 = 0b10;

/// Encodes the row for `table`, with the names of the indexes that are on it.
pub(crate) fn encode_table_row(table: &Table, index_names: &[String]) -> Vec<u8> {
    let mut out = vec![FORMAT_VERSION, KIND_TABLE];
    put_string(&mut out, &table.name);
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
        out.push(flags);
    }
    put_count(&mut out, index_names.len());
    for name in index_names {
        put_string(&mut out, name);
    }
    out
}

/// Decodes the row stored under the key of table `name`. Returns the table and the names of its
/// indexes.
pub(crate) fn decode_table_row(name: &str, bytes: &[u8]) -> CatalogResult<(Table, Vec<String>)> {
    let mut reader = CatalogReader::new(bytes);
    expect_header(&mut reader, KIND_TABLE)?;
    let stored_name = reader.string()?;
    if stored_name != name {
        return Err(CatalogError::corrupt(format!(
            "table row for `{name}` holds the name `{stored_name}`"
        )));
    }
    let column_count = reader.u32()?;
    let mut columns = Vec::new();
    for _ in 0..column_count {
        let column_name = reader.string()?;
        let data_type = data_type_from_code(reader.u8()?)?;
        let flags = reader.u8()?;
        if flags & !(FLAG_NULLABLE | FLAG_PRIMARY_KEY) != 0 {
            return Err(CatalogError::corrupt("column flags have unknown bits set"));
        }
        columns.push(Column {
            name: column_name,
            data_type,
            nullable: flags & FLAG_NULLABLE != 0,
            primary_key: flags & FLAG_PRIMARY_KEY != 0,
        });
    }
    let index_count = reader.u32()?;
    let mut index_names = Vec::new();
    for _ in 0..index_count {
        index_names.push(reader.string()?);
    }
    reader.finish()?;
    Ok((
        Table {
            name: stored_name,
            columns,
        },
        index_names,
    ))
}

/// Encodes the row for `index`.
pub(crate) fn encode_index_row(index: &Index) -> Vec<u8> {
    let mut out = vec![FORMAT_VERSION, KIND_INDEX];
    put_string(&mut out, &index.name);
    put_string(&mut out, &index.table);
    put_count(&mut out, index.columns.len());
    for column in &index.columns {
        put_string(&mut out, column);
    }
    out.push(u8::from(index.unique));
    out
}

/// Decodes the row stored under the key of index `name`.
pub(crate) fn decode_index_row(name: &str, bytes: &[u8]) -> CatalogResult<Index> {
    let mut reader = CatalogReader::new(bytes);
    expect_header(&mut reader, KIND_INDEX)?;
    let stored_name = reader.string()?;
    if stored_name != name {
        return Err(CatalogError::corrupt(format!(
            "index row for `{name}` holds the name `{stored_name}`"
        )));
    }
    let table = reader.string()?;
    let column_count = reader.u32()?;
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
    Ok(Index {
        name: stored_name,
        table,
        columns,
        unique,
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
fn data_type_code(data_type: DataType) -> u8 {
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

fn data_type_from_code(code: u8) -> CatalogResult<DataType> {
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

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_count(out, value.len());
    out.extend_from_slice(value.as_bytes());
}

fn put_count(out: &mut Vec<u8>, count: usize) {
    // Names and column lists are bounded by the key and value limits of the tree, which are far
    // below u32::MAX, so the length always fits.
    let count = u32::try_from(count).expect("catalog counts fit in u32");
    out.extend_from_slice(&count.to_be_bytes());
}

#[cfg(test)]
#[path = "catalog_codec_tests.rs"]
mod tests;
