use crate::index::Index;
use crate::table::Table;

/// Read access to the schema that the binder checks names against.
///
/// Lookups use exact names. Identifiers are folded at parse time, so the catalog does not fold
/// case again. All methods return owned values, so a catalog backed by storage can implement
/// them without keeping its own copies alive.
pub trait Catalog {
    /// The table with this name, if it exists.
    fn table(&self, name: &str) -> Option<Table>;

    /// The index with this name, if it exists.
    fn index(&self, name: &str) -> Option<Index>;

    /// Every index on the table `table`, in creation order. Empty when the table has none or does
    /// not exist. The binder uses it to find the unique keys that a foreign key may reference.
    fn indexes_on(&self, table: &str) -> Vec<Index>;
}
