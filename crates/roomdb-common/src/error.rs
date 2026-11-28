use std::io;

/// Errors returned by RoomDB.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The underlying file system or device failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// On-disk data failed validation: bad magic, checksum or structure.
    #[error("corrupt database: {0}")]
    Corrupt(String),

    /// A key is larger than the per-page limit.
    #[error("key of {len} bytes exceeds the maximum of {max} bytes")]
    KeyTooLarge {
        /// Length of the rejected key.
        len: usize,
        /// Largest accepted key length for this page size.
        max: usize,
    },

    /// A value is larger than the inline limit. Overflow pages are not in M1.
    #[error("value of {len} bytes exceeds the inline maximum of {max} bytes")]
    ValueTooLarge {
        /// Length of the rejected value.
        len: usize,
        /// Largest accepted value length for this page size.
        max: usize,
    },

    /// The requested page size is not a supported power of two.
    #[error("unsupported page size {0}; must be a power of two from 4096 to 65536")]
    BadPageSize(u32),

    /// A write was attempted outside a transaction.
    #[error("no transaction is active")]
    NoTransaction,

    /// A write was attempted in a read-only snapshot transaction.
    #[error("transaction is read-only")]
    ReadOnlyTransaction,

    /// A write, commit of a write transaction or checkpoint was attempted on a database
    /// opened read-only.
    #[error("database was opened read-only")]
    ReadOnlyDatabase,

    /// Another process holds the database's write lease.
    #[error("database is locked by another writer")]
    Locked,

    /// The snapshot was held longer than the database's transaction age limit, so the writer
    /// expired it. Its reads have ended; begin a new snapshot to read again.
    #[error("snapshot is older than the transaction age limit and has ended")]
    SnapshotTooOld,

    /// The transaction age limit must be at least one nanosecond.
    #[error("transaction age limit must be at least one nanosecond")]
    BadTransactionAge,

    /// An undo threshold (the alert or the automatic purge) must be at least one byte.
    #[error("undo thresholds must be at least one byte")]
    BadUndoThreshold,

    /// The transaction was older than the database's age limit, so it was rolled back.
    /// Begin a new one to continue.
    #[error("transaction is older than the age limit and has been rolled back")]
    TransactionTooOld,

    /// Every process slot of this database is in use, so no more processes can open it.
    #[error("too many processes have this database open")]
    TooManyProcesses,

    /// Another open transaction holds a lock this operation needs. Retry after it ends.
    #[error("conflict: {0}")]
    Conflict(String),

    /// A key-value write used a key in the SQL keyspace. A key that starts with `0xff` belongs to
    /// the SQL catalog, and a key-value write to it would corrupt SQL data, so it is refused.
    #[error("key starts with byte 0xff, which is reserved for the SQL catalog")]
    ReservedKey,

    /// The operation is not implemented yet for this backend.
    #[error("not supported yet: {0}")]
    Unsupported(&'static str),
}

/// Convenience alias for results that fail with [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
