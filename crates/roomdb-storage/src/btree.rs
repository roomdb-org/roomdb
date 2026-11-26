//! The B+tree: ordered key/value storage with transactions, key locks and logical undo.
//!
//! Concurrency (M3, first step): each key is locked exclusively by the transaction
//! that touches it, from first access until commit or rollback. A conflicting
//! access fails at once with [`Error::Conflict`]; nothing blocks, so there is no
//! waiting and no deadlock. Transactions that never touch the same key therefore
//! run in any interleaving and see a serializable result. MVCC snapshots replace
//! this later.
//!
//! Undo is logical: a key operation is undone by running its inverse by key, so a
//! rollback never restores raw bytes that another transaction may share.
//!
//! Limits: keys up to `page_size / 8` bytes and values up to `page_size / 4` bytes,
//! both stored inline. Overflow pages are not implemented. Deletes merge nothing
//! except empty pages, which return to the free list.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use roomdb_common::{Error, Result, Vfs};

use crate::engine::Engine;
use crate::node::{Node, split_internal, split_leaf};
use crate::pager::{PageId, check_page_size, corrupt};
use crate::tuple::{self, TupleHeader};
use crate::wal::{Lsn, Record, TxnId};

/// An ordered key-value store on one database, with its log and control file beside it.
pub struct BTree<V: Vfs> {
    eng: Engine<V::File>,
    /// Which open transaction holds each key.
    locks: BTreeMap<Vec<u8>, TxnId>,
    /// The keys each open transaction holds, for release at its end.
    held: BTreeMap<TxnId, Vec<Vec<u8>>>,
}

impl<V: Vfs> fmt::Debug for BTree<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BTree")
            .field("page_size", &self.page_size())
            .finish_non_exhaustive()
    }
}

/// A child split that the parent must absorb.
struct Split {
    sep: Vec<u8>,
    right: PageId,
}

/// Outcome of a delete below some node.
struct Removal {
    found: bool,
    /// The node freed its own page because it became empty.
    empty: bool,
}

/// The data file's name is `path`; its log and control file are `path-wal` and `path-ctl`.
fn companion_names(path: &str) -> [String; 3] {
    [
        path.to_owned(),
        format!("{path}-wal"),
        format!("{path}-ctl"),
    ]
}

impl<V: Vfs> BTree<V> {
    /// Creates a new database. Fails if any of its files already exists.
    pub fn create(vfs: &V, path: &str, page_size: u32, cache_pages: usize) -> Result<Self> {
        let size = check_page_size(page_size)?;
        let [data, wal, ctl] = companion_names(path);
        let data = vfs.create(&data)?;
        let wal = vfs.create(&wal)?;
        let ctl = vfs.create(&ctl)?;
        vfs.sync_dir(parent_dir(path))?;
        Ok(Self {
            eng: Engine::create(data, wal, ctl, size, cache_pages)?,
            locks: BTreeMap::new(),
            held: BTreeMap::new(),
        })
    }

    /// Opens a database. If the last run ended with transactions still open, they
    /// are rolled back and a checkpoint is written before this returns.
    pub fn open(vfs: &V, path: &str, cache_pages: usize) -> Result<Self> {
        let [data, wal, ctl] = companion_names(path);
        let data = vfs.open(&data)?;
        let wal = vfs.open(&wal)?;
        let ctl = vfs.open(&ctl)?;
        let mut tree = Self {
            eng: Engine::open(data, wal, ctl, cache_pages)?,
            locks: BTreeMap::new(),
            held: BTreeMap::new(),
        };
        let mut losers = tree.eng.open_txns();
        losers.sort_by_key(|&(_, last)| std::cmp::Reverse(last));
        for (txn, _) in losers {
            tree.rollback(txn)?;
        }
        tree.eng.checkpoint()?;
        Ok(tree)
    }

    /// Starts a transaction and returns its id.
    pub fn begin(&mut self) -> Result<TxnId> {
        self.eng.begin()
    }

    /// Commits a transaction. Returns once its changes are durable.
    pub fn commit(&mut self, txn: TxnId) -> Result<()> {
        self.eng.commit(txn)?;
        self.release(txn);
        Ok(())
    }

    /// Undoes a transaction's changes and ends it.
    pub fn rollback(&mut self, txn: TxnId) -> Result<()> {
        let last = self.eng.last_of(txn)?;
        self.undo_chain(txn, last, 0)?;
        self.eng.abort(txn)?;
        self.eng.reload_header()?;
        self.release(txn);
        Ok(())
    }

    /// Writes a checkpoint, which bounds how much log recovery must replay.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.eng.checkpoint()
    }

    /// Page size in bytes, as recorded at creation.
    pub fn page_size(&self) -> usize {
        self.eng.header().page_size
    }

    /// Largest accepted key, in bytes.
    pub fn max_key_len(&self) -> usize {
        self.page_size() / 8
    }

    /// Largest accepted value, in bytes.
    pub fn max_value_len(&self) -> usize {
        self.page_size() / 4
    }

    /// Returns the value stored under `key`, if any. Locks the key for `txn`.
    pub fn get(&mut self, txn: TxnId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.lock(txn, key)?;
        self.get_raw(key)
    }

    /// Inserts `key`, or replaces its value. Locks the key for `txn`.
    pub fn put(&mut self, txn: TxnId, key: &[u8], value: &[u8]) -> Result<()> {
        if key.len() > self.max_key_len() {
            return Err(Error::KeyTooLarge {
                len: key.len(),
                max: self.max_key_len(),
            });
        }
        if value.len() > self.max_value_len() {
            return Err(Error::ValueTooLarge {
                len: value.len(),
                max: self.max_value_len(),
            });
        }
        self.lock(txn, key)?;
        let old = self.get_raw(key)?;
        let start = self.eng.last_of(txn)?;
        if let Err(e) = self.put_physical(txn, key, value) {
            self.undo_to(txn, start)?;
            return Err(e);
        }
        self.eng.log_op(txn, key, old, start)
    }

    /// Removes `key`. Returns whether it was present. Locks the key for `txn`.
    pub fn delete(&mut self, txn: TxnId, key: &[u8]) -> Result<bool> {
        self.lock(txn, key)?;
        let Some(old) = self.get_raw(key)? else {
            return Ok(false);
        };
        let start = self.eng.last_of(txn)?;
        match self.remove_physical(txn, key) {
            Ok(true) => {}
            Ok(false) => return Err(corrupt("key vanished during delete")),
            Err(e) => {
                self.undo_to(txn, start)?;
                return Err(e);
            }
        }
        self.eng.log_op(txn, key, Some(old), start)?;
        Ok(true)
    }

    /// The transaction that last wrote `key`, if the key is present. Reads the header only.
    #[cfg(test)]
    pub(crate) fn writer_of(&mut self, key: &[u8]) -> Result<Option<TxnId>> {
        let mut id = self.eng.header().root;
        loop {
            match self.load(id)? {
                Node::Leaf { keys, values } => {
                    return match keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                        Ok(i) => Ok(Some(tuple::decode(&values[i])?.0.writer)),
                        Err(_) => Ok(None),
                    };
                }
                Node::Internal { seps, children } => {
                    id = children[seps.partition_point(|s| s.as_slice() <= key)];
                }
            }
        }
    }

    /// Every entry, in key order. Intended for tests and tools; reads the whole tree
    /// without taking locks, so call it with no conflicting transaction open.
    pub fn entries(&mut self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let root = self.eng.header().root;
        self.collect(root, &mut out)?;
        Ok(out)
    }

    /// Verifies structure: key order, separator bounds, uniform leaf depth, non-empty
    /// nodes, and that every page is either reachable or on the free list.
    pub fn check(&mut self) -> Result<()> {
        let root = self.eng.header().root;
        let mut seen = BTreeSet::new();
        seen.insert(0);
        let mut leaf_depth = None;
        self.check_node(root, None, None, 0, true, &mut seen, &mut leaf_depth)?;
        for id in self.eng.free_list()? {
            if !seen.insert(id) {
                return Err(Error::Corrupt(format!(
                    "page {id} is both reachable and free"
                )));
            }
        }
        let count = self.eng.header().page_count;
        if seen.len() as u64 != count {
            return Err(Error::Corrupt(format!(
                "{} of {count} pages are neither reachable nor free",
                count as i64 - seen.len() as i64
            )));
        }
        Ok(())
    }

    /// Takes the key's lock for `txn`, or fails if another open transaction holds it.
    fn lock(&mut self, txn: TxnId, key: &[u8]) -> Result<()> {
        self.eng.last_of(txn)?;
        match self.locks.get(key) {
            Some(&owner) if owner != txn => Err(Error::Conflict(format!(
                "key is locked by transaction {owner}"
            ))),
            Some(_) => Ok(()),
            None => {
                self.locks.insert(key.to_vec(), txn);
                self.held.entry(txn).or_default().push(key.to_vec());
                Ok(())
            }
        }
    }

    fn release(&mut self, txn: TxnId) {
        for key in self.held.remove(&txn).unwrap_or_default() {
            if self.locks.get(&key) == Some(&txn) {
                self.locks.remove(&key);
            }
        }
    }

    /// Undoes a transaction's records back to `stop`, which the caller marks as the
    /// point before a failed operation. Only that operation's records lie after it.
    fn undo_to(&mut self, txn: TxnId, stop: Lsn) -> Result<()> {
        let last = self.eng.last_of(txn)?;
        self.undo_chain(txn, last, stop)?;
        self.eng.reload_header()
    }

    /// Walks a transaction's records from `from` back to `stop` (exclusive), undoing
    /// each one. Operations already completed are skipped in one step, because their
    /// `Op` record points past their physical changes.
    fn undo_chain(&mut self, txn: TxnId, from: Lsn, stop: Lsn) -> Result<()> {
        let mut next = from;
        while next != stop && next != 0 {
            match self.eng.read_record(next)? {
                Record::Begin { .. } => break,
                Record::Update {
                    prev,
                    page,
                    offset,
                    before,
                    ..
                } => {
                    self.eng.undo_physical(txn, page, offset, &before, prev)?;
                    next = prev;
                }
                Record::Clr { undo_next, .. } | Record::Compensate { undo_next, .. } => {
                    next = undo_next;
                }
                Record::Op { prev, key, old, .. } => {
                    self.apply_inverse(txn, &key, old)?;
                    self.eng.log_compensate(txn, prev)?;
                    next = prev;
                }
                other => {
                    return Err(corrupt(format!(
                        "undo of transaction {txn} reached {other:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Runs the inverse of a key operation: restore the old value, or remove the key.
    fn apply_inverse(&mut self, txn: TxnId, key: &[u8], old: Option<Vec<u8>>) -> Result<()> {
        match old {
            Some(value) => self.put_physical(txn, key, &value),
            None => self.remove_physical(txn, key).map(|_| ()),
        }
    }

    fn get_raw(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut id = self.eng.header().root;
        loop {
            match self.load(id)? {
                Node::Leaf { keys, values } => {
                    return match keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                        Ok(i) => Ok(Some(tuple::decode(&values[i])?.1.to_vec())),
                        Err(_) => Ok(None),
                    };
                }
                Node::Internal { seps, children } => {
                    id = children[seps.partition_point(|s| s.as_slice() <= key)];
                }
            }
        }
    }

    fn put_physical(&mut self, txn: TxnId, key: &[u8], value: &[u8]) -> Result<()> {
        let root = self.eng.header().root;
        let header = TupleHeader {
            writer: txn,
            tombstone: false,
            undo: 0,
        };
        let stored = tuple::encode(header, value);
        if let Some(split) = self.insert_at(txn, root, key, &stored)? {
            let new_root = self.eng.allocate(txn)?;
            let node = Node::Internal {
                seps: vec![split.sep],
                children: vec![root, split.right],
            };
            self.eng
                .write(txn, new_root, node.encode(self.page_size()))?;
            self.eng.set_root(txn, new_root)?;
        }
        Ok(())
    }

    fn remove_physical(&mut self, txn: TxnId, key: &[u8]) -> Result<bool> {
        let root = self.eng.header().root;
        let removal = self.delete_at(txn, root, key)?;
        if !removal.found {
            return Ok(false);
        }
        if removal.empty {
            // The root freed itself. The tree still needs a root, so start a fresh empty leaf.
            let id = self.eng.allocate(txn)?;
            let leaf = Node::Leaf {
                keys: Vec::new(),
                values: Vec::new(),
            };
            self.eng.write(txn, id, leaf.encode(self.page_size()))?;
            self.eng.set_root(txn, id)?;
        }
        self.collapse_root(txn)?;
        Ok(true)
    }

    fn load(&mut self, id: PageId) -> Result<Node> {
        Node::decode(&self.eng.read(id)?)
    }

    fn insert_at(
        &mut self,
        txn: TxnId,
        id: PageId,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<Split>> {
        match self.load(id)? {
            Node::Leaf {
                mut keys,
                mut values,
            } => {
                match keys.binary_search_by(|k| k.as_slice().cmp(key)) {
                    Ok(i) => values[i] = value.to_vec(),
                    Err(i) => {
                        keys.insert(i, key.to_vec());
                        values.insert(i, value.to_vec());
                    }
                }
                self.store_leaf(txn, id, keys, values)
            }
            Node::Internal {
                mut seps,
                mut children,
            } => {
                let idx = seps.partition_point(|s| s.as_slice() <= key);
                let Some(split) = self.insert_at(txn, children[idx], key, value)? else {
                    return Ok(None);
                };
                seps.insert(idx, split.sep);
                children.insert(idx + 1, split.right);
                self.store_internal(txn, id, seps, children)
            }
        }
    }

    fn store_leaf(
        &mut self,
        txn: TxnId,
        id: PageId,
        mut keys: Vec<Vec<u8>>,
        mut values: Vec<Vec<u8>>,
    ) -> Result<Option<Split>> {
        let page_size = self.page_size();
        if Node::leaf_len(&keys, &values) <= page_size {
            self.eng
                .write(txn, id, Node::Leaf { keys, values }.encode(page_size))?;
            return Ok(None);
        }
        let sizes: Vec<usize> = keys
            .iter()
            .zip(&values)
            .map(|(k, v)| Node::leaf_entry_len(k, v))
            .collect();
        let at = split_leaf(&sizes, page_size)?;
        let right_keys = keys.split_off(at);
        let right_values = values.split_off(at);
        let sep = right_keys[0].clone();
        let right = self.eng.allocate(txn)?;
        self.eng
            .write(txn, id, Node::Leaf { keys, values }.encode(page_size))?;
        self.eng.write(
            txn,
            right,
            Node::Leaf {
                keys: right_keys,
                values: right_values,
            }
            .encode(page_size),
        )?;
        Ok(Some(Split { sep, right }))
    }

    fn store_internal(
        &mut self,
        txn: TxnId,
        id: PageId,
        mut seps: Vec<Vec<u8>>,
        mut children: Vec<PageId>,
    ) -> Result<Option<Split>> {
        let page_size = self.page_size();
        if Node::internal_len(&seps) <= page_size {
            self.eng
                .write(txn, id, Node::Internal { seps, children }.encode(page_size))?;
            return Ok(None);
        }
        let sizes: Vec<usize> = seps.iter().map(|s| Node::sep_entry_len(s)).collect();
        let m = split_internal(&sizes, page_size)?;
        let mut right_seps = seps.split_off(m);
        let promoted = right_seps.remove(0);
        let right_children = children.split_off(m + 1);
        let right = self.eng.allocate(txn)?;
        self.eng
            .write(txn, id, Node::Internal { seps, children }.encode(page_size))?;
        self.eng.write(
            txn,
            right,
            Node::Internal {
                seps: right_seps,
                children: right_children,
            }
            .encode(page_size),
        )?;
        Ok(Some(Split {
            sep: promoted,
            right,
        }))
    }

    fn delete_at(&mut self, txn: TxnId, id: PageId, key: &[u8]) -> Result<Removal> {
        match self.load(id)? {
            Node::Leaf {
                mut keys,
                mut values,
            } => {
                let Ok(i) = keys.binary_search_by(|k| k.as_slice().cmp(key)) else {
                    return Ok(Removal {
                        found: false,
                        empty: false,
                    });
                };
                keys.remove(i);
                values.remove(i);
                if keys.is_empty() {
                    self.eng.free(txn, id)?;
                    return Ok(Removal {
                        found: true,
                        empty: true,
                    });
                }
                let page_size = self.page_size();
                self.eng
                    .write(txn, id, Node::Leaf { keys, values }.encode(page_size))?;
                Ok(Removal {
                    found: true,
                    empty: false,
                })
            }
            Node::Internal {
                mut seps,
                mut children,
            } => {
                let idx = seps.partition_point(|s| s.as_slice() <= key);
                let removal = self.delete_at(txn, children[idx], key)?;
                if !removal.found || !removal.empty {
                    return Ok(removal);
                }
                // The emptied child is gone. Drop its pointer and the separator that bounded it.
                if idx == 0 {
                    children.remove(0);
                    if !seps.is_empty() {
                        seps.remove(0);
                    }
                } else {
                    children.remove(idx);
                    seps.remove(idx - 1);
                }
                if children.is_empty() {
                    self.eng.free(txn, id)?;
                    return Ok(Removal {
                        found: true,
                        empty: true,
                    });
                }
                let page_size = self.page_size();
                self.eng
                    .write(txn, id, Node::Internal { seps, children }.encode(page_size))?;
                Ok(Removal {
                    found: true,
                    empty: false,
                })
            }
        }
    }

    /// Replaces an internal root that has a single child with that child.
    fn collapse_root(&mut self, txn: TxnId) -> Result<()> {
        loop {
            let root = self.eng.header().root;
            match self.load(root)? {
                Node::Internal { children, .. } if children.len() == 1 => {
                    self.eng.free(txn, root)?;
                    self.eng.set_root(txn, children[0])?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn collect(&mut self, id: PageId, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        match self.load(id)? {
            Node::Leaf { keys, values } => {
                for (key, stored) in keys.into_iter().zip(values) {
                    out.push((key, tuple::decode(&stored)?.1.to_vec()));
                }
            }
            Node::Internal { children, .. } => {
                for child in children {
                    self.collect(child, out)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_node(
        &mut self,
        id: PageId,
        lo: Option<Vec<u8>>,
        hi: Option<Vec<u8>>,
        depth: usize,
        is_root: bool,
        seen: &mut BTreeSet<PageId>,
        leaf_depth: &mut Option<usize>,
    ) -> Result<()> {
        if !seen.insert(id) {
            return Err(Error::Corrupt(format!(
                "page {id} is referenced more than once"
            )));
        }
        let within =
            |k: &[u8]| lo.as_deref().is_none_or(|l| k >= l) && hi.as_deref().is_none_or(|h| k < h);
        match self.load(id)? {
            Node::Leaf { keys, values } => {
                for stored in &values {
                    tuple::decode(stored)?;
                }
                if keys.is_empty() && !is_root {
                    return Err(Error::Corrupt(format!(
                        "leaf {id} is empty but not the root"
                    )));
                }
                if !keys.windows(2).all(|w| w[0] < w[1]) {
                    return Err(Error::Corrupt(format!(
                        "leaf {id} keys are not strictly increasing"
                    )));
                }
                if !keys.iter().all(|k| within(k)) {
                    return Err(Error::Corrupt(format!(
                        "leaf {id} has a key outside its separator bounds"
                    )));
                }
                match *leaf_depth {
                    None => *leaf_depth = Some(depth),
                    Some(d) if d != depth => {
                        return Err(Error::Corrupt("leaves are at different depths".into()));
                    }
                    Some(_) => {}
                }
            }
            Node::Internal { seps, children } => {
                if children.len() != seps.len() + 1 {
                    return Err(Error::Corrupt(format!(
                        "internal {id} has {} children for {} separators",
                        children.len(),
                        seps.len()
                    )));
                }
                if !seps.windows(2).all(|w| w[0] < w[1]) || !seps.iter().all(|s| within(s)) {
                    return Err(Error::Corrupt(format!(
                        "internal {id} separators are out of order or bounds"
                    )));
                }
                for (i, child) in children.into_iter().enumerate() {
                    let child_lo = if i == 0 {
                        lo.clone()
                    } else {
                        Some(seps[i - 1].clone())
                    };
                    let child_hi = if i == seps.len() {
                        hi.clone()
                    } else {
                        Some(seps[i].clone())
                    };
                    self.check_node(
                        child,
                        child_lo,
                        child_hi,
                        depth + 1,
                        false,
                        seen,
                        leaf_depth,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}
