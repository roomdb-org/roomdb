use crate::index::Index;

/// An index row as stored: the index definition and its id.
///
/// The id is the prefix of every entry key of the index. It is assigned once, at `CREATE INDEX`,
/// and a committed id is never reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredIndex {
    /// The index id.
    pub(crate) id: u32,
    /// The index definition.
    pub(crate) index: Index,
}
