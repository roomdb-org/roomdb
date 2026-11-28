//! Errors from the stored catalog: name errors from the binder's vocabulary, storage failures, and
//! reserved keys.

use crate::error::Error;

/// Why a catalog operation failed.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// A name or definition check failed, such as a table that already exists or is missing.
    #[error(transparent)]
    Sql(#[from] Error),
    /// The storage layer failed. A [`roomdb_common::Error::Conflict`] means another open
    /// transaction holds a key this one needs. Retry after it ends.
    #[error(transparent)]
    Storage(#[from] roomdb_common::Error),
    /// A user key starts with the byte reserved for catalog rows.
    #[error("key starts with byte 0xff, which is reserved for the catalog")]
    ReservedKey,
    /// The table and index id counter has reached the last id that keys can use. Ids are never
    /// reused once committed, so this is final for the database.
    #[error("no table or index ids are left")]
    IdsExhausted,
}

/// Result type for the stored catalog.
pub type CatalogResult<T> = std::result::Result<T, CatalogError>;

impl CatalogError {
    /// Whether this is a write conflict with another open transaction. The caller may retry.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Storage(roomdb_common::Error::Conflict(_)))
    }

    /// A stored catalog row that does not decode, or that disagrees with another row.
    pub(crate) fn corrupt(message: impl Into<String>) -> Self {
        Self::Storage(roomdb_common::Error::Corrupt(message.into()))
    }
}
