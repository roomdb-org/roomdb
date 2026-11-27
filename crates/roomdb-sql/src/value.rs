//! SQL values as the row layer holds them.

use std::cmp::Ordering;

use crate::ast::DataType;
use crate::key_codec::encode_key_value;

/// A value in a row or a key. NULL is a value of every column type.
///
/// The row layer stores TEXT, BLOB, BOOLEAN, INTEGER and REAL. A TIMESTAMP column or a column of
/// type NULL can be created, but the row layer refuses to read or write its rows, so no `Value` has
/// those types.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// NULL.
    Null,
    /// An INTEGER.
    Integer(i64),
    /// A REAL. Never NaN in a stored row or a key.
    Real(f64),
    /// A TEXT value.
    Text(String),
    /// A BLOB value.
    Blob(Vec<u8>),
    /// A BOOLEAN value.
    Boolean(bool),
}

impl Value {
    /// The type of the value. NULL has [`DataType::Null`].
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Integer(_) => DataType::Integer,
            Self::Real(_) => DataType::Real,
            Self::Text(_) => DataType::Text,
            Self::Blob(_) => DataType::Blob,
            Self::Boolean(_) => DataType::Boolean,
        }
    }

    /// Whether the value is NULL.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// The total order that keys use: the byte order of the key encoding. NULL sorts first. Values
    /// of one type sort by value. A column holds one type, so values of different types are never
    /// compared in a key.
    pub fn key_order(&self, other: &Self) -> Ordering {
        encode_key_value(self).cmp(&encode_key_value(other))
    }
}

#[cfg(test)]
#[path = "value_tests.rs"]
mod tests;
