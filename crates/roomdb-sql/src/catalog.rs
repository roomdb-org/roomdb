use crate::index::Index;
use crate::table::Table;

/// Read access to the schema that the binder checks names against.
///
/// Lookups use exact names. Identifiers are folded at parse time, so the catalog does not fold
/// case again. Both methods return owned values, so a catalog backed by storage can implement
/// them without keeping its own copies alive.
pub trait Catalog {
    /// The table with this name, if it exists.
    fn table(&self, name: &str) -> Option<Table>;

    /// The index with this name, if it exists.
    fn index(&self, name: &str) -> Option<Index>;
}
