//! A value read from a row, by a query or by a SELECT in a script.

/// The type of a [`Value`]. NULL has [`DataType::Null`].
///
/// The enum is `#[non_exhaustive]`: a match needs a wildcard arm, so a new column type is not a
/// breaking change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DataType {
    /// INTEGER, a 64-bit signed integer.
    Integer,
    /// REAL, a 64-bit float. It is never NaN.
    Real,
    /// TEXT.
    Text,
    /// BLOB, a byte string.
    Blob,
    /// BOOLEAN.
    Boolean,
    /// TIMESTAMP, read with [`Value::as_timestamp`].
    Timestamp,
    /// NULL.
    Null,
}

/// A SQL value: NULL, or a value of one column type.
///
/// Read it with [`Value::data_type`] and the `as_*` accessors. Each accessor returns `Some` for its
/// own type and `None` for any other, so a value is read with the accessor that matches its type.
/// The value's representation is not exposed, so a new column type does not break user code.
#[derive(Debug, Clone, PartialEq)]
pub struct Value {
    inner: roomdb_sql::Value,
}

impl Value {
    pub(crate) fn from_sql(inner: roomdb_sql::Value) -> Self {
        Self { inner }
    }

    /// The type of the value. NULL has [`DataType::Null`].
    pub fn data_type(&self) -> DataType {
        data_type_from_sql(self.inner.data_type())
    }

    /// Whether the value is NULL.
    pub fn is_null(&self) -> bool {
        self.inner.is_null()
    }

    /// The INTEGER, or `None` for any other type.
    pub fn as_integer(&self) -> Option<i64> {
        match &self.inner {
            roomdb_sql::Value::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// The REAL, or `None` for any other type.
    pub fn as_real(&self) -> Option<f64> {
        match &self.inner {
            roomdb_sql::Value::Real(value) => Some(*value),
            _ => None,
        }
    }

    /// The TEXT, or `None` for any other type.
    pub fn as_text(&self) -> Option<&str> {
        match &self.inner {
            roomdb_sql::Value::Text(value) => Some(value.as_str()),
            _ => None,
        }
    }

    /// The BLOB bytes, or `None` for any other type.
    pub fn as_blob(&self) -> Option<&[u8]> {
        match &self.inner {
            roomdb_sql::Value::Blob(value) => Some(value.as_slice()),
            _ => None,
        }
    }

    /// The BOOLEAN, or `None` for any other type.
    pub fn as_boolean(&self) -> Option<bool> {
        match &self.inner {
            roomdb_sql::Value::Boolean(value) => Some(*value),
            _ => None,
        }
    }

    /// The TIMESTAMP as microseconds since 1970-01-01 00:00:00 UTC, or `None` for any other type.
    pub fn as_timestamp(&self) -> Option<i64> {
        match &self.inner {
            roomdb_sql::Value::Timestamp(value) => Some(*value),
            _ => None,
        }
    }
}

fn data_type_from_sql(data_type: roomdb_sql::ast::DataType) -> DataType {
    use roomdb_sql::ast::DataType as Sql;
    match data_type {
        Sql::Integer => DataType::Integer,
        Sql::Real => DataType::Real,
        Sql::Text => DataType::Text,
        Sql::Blob => DataType::Blob,
        Sql::Boolean => DataType::Boolean,
        Sql::Timestamp => DataType::Timestamp,
        Sql::Null => DataType::Null,
    }
}

#[cfg(test)]
#[path = "value_tests.rs"]
mod tests;
