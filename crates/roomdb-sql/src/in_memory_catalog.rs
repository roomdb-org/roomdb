use std::collections::BTreeMap;

use crate::catalog::Catalog;
use crate::index::Index;
use crate::table::Table;

/// A catalog held in memory, with no storage and no transactions. It serves binder tests and any
/// caller that binds against a schema it builds itself. Adding an entry whose name is already in
/// use replaces the old entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InMemoryCatalog {
    tables: BTreeMap<String, Table>,
    indexes: BTreeMap<String, Index>,
}

impl InMemoryCatalog {
    /// An empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a table, keyed by its name.
    pub fn add_table(&mut self, table: Table) {
        self.tables.insert(table.name.clone(), table);
    }

    /// Adds an index, keyed by its name.
    pub fn add_index(&mut self, index: Index) {
        self.indexes.insert(index.name.clone(), index);
    }
}

impl Catalog for InMemoryCatalog {
    fn table(&self, name: &str) -> Option<Table> {
        self.tables.get(name).cloned()
    }

    fn index(&self, name: &str) -> Option<Index> {
        self.indexes.get(name).cloned()
    }

    fn indexes_on(&self, table: &str) -> Vec<Index> {
        self.indexes
            .values()
            .filter(|index| index.table == table)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
#[path = "in_memory_catalog_tests.rs"]
mod tests;
