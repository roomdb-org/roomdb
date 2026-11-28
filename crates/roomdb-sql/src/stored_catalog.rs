use std::cell::RefCell;
use std::fmt;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::catalog::Catalog;
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_ops::{load_index, load_table};
use crate::index::Index;
use crate::table::Table;

/// The catalog as one transaction sees it. Table and index definitions are read from the tree
/// through `txn`, so a read-write transaction sees its own changes, and a snapshot sees the
/// catalog as it was when it began.
///
/// The [`Catalog`] trait returns `Option` and cannot report errors. A storage failure during a
/// lookup therefore makes that lookup return `None`, and the first such failure is kept. Call
/// [`StoredCatalog::finish`] after binding and before trusting the result. The binder can report
/// `UnknownTable` for a table that exists but could not be read.
///
/// Each lookup is a point read. Listing every table and index is done by [`crate::list_tables`]
/// and [`crate::list_indexes`], which take the transaction directly.
pub struct StoredCatalog<'a, V: Vfs> {
    tree: RefCell<&'a mut BTree<V>>,
    txn: TxnId,
    first_error: RefCell<Option<CatalogError>>,
}

impl<'a, V: Vfs> StoredCatalog<'a, V> {
    /// The catalog as transaction `txn` sees it. `txn` may be a read-write transaction, a
    /// snapshot, or a read-committed transaction, as begun on `tree`.
    pub fn new(tree: &'a mut BTree<V>, txn: TxnId) -> Self {
        Self {
            tree: RefCell::new(tree),
            txn,
            first_error: RefCell::new(None),
        }
    }

    /// The transaction the lookups read through.
    pub fn txn(&self) -> TxnId {
        self.txn
    }

    /// Ends the lookups. Returns the first storage error that a lookup hit, so the caller can
    /// tell a failed read from a missing name.
    ///
    /// # Errors
    ///
    /// The first [`CatalogError`] from a lookup, if any lookup failed.
    pub fn finish(self) -> CatalogResult<()> {
        match self.first_error.into_inner() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn lookup<T>(
        &self,
        read: impl FnOnce(&mut BTree<V>, TxnId) -> CatalogResult<Option<T>>,
    ) -> Option<T> {
        let mut tree = self.tree.borrow_mut();
        match read(&mut **tree, self.txn) {
            Ok(found) => found,
            Err(error) => {
                let mut first = self.first_error.borrow_mut();
                if first.is_none() {
                    *first = Some(error);
                }
                None
            }
        }
    }
}

impl<V: Vfs> Catalog for StoredCatalog<'_, V> {
    fn table(&self, name: &str) -> Option<Table> {
        self.lookup(|tree, txn| Ok(load_table(tree, txn, name)?.map(|stored| stored.table)))
    }

    fn index(&self, name: &str) -> Option<Index> {
        self.lookup(|tree, txn| Ok(load_index(tree, txn, name)?.map(|stored| stored.index)))
    }

    fn indexes_on(&self, table: &str) -> Vec<Index> {
        self.lookup(|tree, txn| {
            let Some(stored) = load_table(tree, txn, table)? else {
                return Ok(None);
            };
            let mut indexes = Vec::with_capacity(stored.index_names.len());
            for name in &stored.index_names {
                if let Some(index) = load_index(tree, txn, name)? {
                    indexes.push(index.index);
                }
            }
            Ok(Some(indexes))
        })
        .unwrap_or_default()
    }
}

impl<V: Vfs> fmt::Debug for StoredCatalog<'_, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCatalog")
            .field("txn", &self.txn)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "stored_catalog_tests.rs"]
mod tests;
