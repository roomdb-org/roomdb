//! Errors from the row layer: constraint refusals, value checks, and storage failures.
//!
//! A write that returns an error may already have written part of the statement, because there are
//! no savepoints. The caller must roll back the transaction after any error from a write.

use crate::catalog_error::CatalogError;
use crate::error::Error;

/// Result type for the row layer.
pub type RowResult<T> = std::result::Result<T, RowError>;

/// Why a row operation failed.
#[derive(Debug, thiserror::Error)]
pub enum RowError {
    /// A name, type or shape check failed, or the table uses a construct the row layer does not
    /// support yet.
    #[error(transparent)]
    Sql(#[from] Error),
    /// The storage layer failed. A [`roomdb_common::Error::Conflict`] means another open transaction
    /// holds a key this one needs. Roll back and retry after it ends.
    #[error(transparent)]
    Storage(#[from] roomdb_common::Error),
    /// A key starts with the byte reserved for catalog rows.
    #[error("key starts with byte 0xff, which is reserved for the catalog")]
    ReservedKey,
    /// A NOT NULL column (or a PRIMARY KEY column) was given NULL.
    #[error("column `{table}.{column}` is NOT NULL, so it cannot be NULL")]
    NotNull {
        /// The table.
        table: String,
        /// The column.
        column: String,
    },
    /// A row with the same primary key already exists.
    #[error("a row with this primary key already exists in `{table}`")]
    DuplicatePrimaryKey {
        /// The table.
        table: String,
    },
    /// Another row already has the same values in a UNIQUE index. NULLs are not compared, so rows
    /// that have a NULL in an indexed column never conflict.
    #[error("a row with the same values already exists in unique index `{index}`")]
    DuplicateUnique {
        /// The index.
        index: String,
    },
    /// A value cannot be stored, such as NaN in a REAL column.
    #[error("invalid value for column `{column}`: {message}")]
    InvalidValue {
        /// The column.
        column: String,
        /// What is wrong with the value.
        message: String,
    },
    /// A key is longer than the tree allows. A key holds the table or index id, the primary key and,
    /// for an index, the indexed values, so long TEXT or BLOB values in those columns can hit this.
    #[error("key of {len} bytes exceeds the maximum of {max} bytes")]
    KeyTooLarge {
        /// The length of the key.
        len: usize,
        /// The longest key the tree allows.
        max: usize,
    },
    /// A row value is longer than the tree allows.
    #[error("row value of {len} bytes exceeds the maximum of {max} bytes")]
    ValueTooLarge {
        /// The length of the value.
        len: usize,
        /// The longest value the tree allows.
        max: usize,
    },
    /// No table or index id is left. A committed id is never reused, so this is final for the
    /// database.
    #[error("no table or index ids are left")]
    IdsExhausted,
    /// A row of `table` names a parent row through a foreign key, and no parent row has the key.
    /// Raised at the end of the statement that wrote the row.
    #[error("foreign key `{constraint}` of `{table}` has no matching row in `{parent}`")]
    ForeignKeyMissingParent {
        /// The referencing table.
        table: String,
        /// The constraint's name, or a description of its columns.
        constraint: String,
        /// The referenced table.
        parent: String,
    },
    /// A parent row is still referenced by a row of `child` through a foreign key with NO ACTION or
    /// RESTRICT, and the statement leaves the reference dangling.
    #[error(
        "row of `{parent}` is still referenced by `{child}` through foreign key `{constraint}`"
    )]
    ForeignKeyStillReferenced {
        /// The referenced table.
        parent: String,
        /// The referencing table.
        child: String,
        /// The constraint's name, or a description of its columns.
        constraint: String,
    },
    /// A CHECK constraint evaluates to FALSE for a row. NULL passes a CHECK.
    #[error("CHECK constraint `{constraint}` of `{table}` is false for a row")]
    CheckViolation {
        /// The table.
        table: String,
        /// The constraint's name, or `CHECK` when it has none.
        constraint: String,
    },
    /// The foreign key actions at the end of one statement do not settle within the round limit.
    /// This happens only when cascades keep changing keys around a cycle of foreign keys.
    #[error("foreign key actions of one statement do not settle after {rounds} rounds")]
    CascadeTooDeep {
        /// The number of rounds that were run.
        rounds: usize,
    },
}

impl RowError {
    /// Whether this is a write conflict with another open transaction. The caller may retry after
    /// rolling back.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Storage(roomdb_common::Error::Conflict(_)))
    }

    /// A stored row or key that does not decode, or that disagrees with the catalog.
    pub(crate) fn corrupt(message: impl Into<String>) -> Self {
        Self::Storage(roomdb_common::Error::Corrupt(message.into()))
    }
}

impl From<CatalogError> for RowError {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Sql(e) => Self::Sql(e),
            CatalogError::Storage(e) => Self::Storage(e),
            CatalogError::ReservedKey => Self::ReservedKey,
            CatalogError::IdsExhausted => Self::IdsExhausted,
        }
    }
}
