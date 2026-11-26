//! The B+tree: ordered key/value storage on top of the storage engine.
//!
//! Limits: keys up to `page_size / 8` bytes and values up to `page_size / 4` bytes,
//! both stored inline. Overflow pages are not implemented. Deletes merge nothing
//! except empty pages, which return to the free list.
//!
//! Writes need an open transaction (see [`BTree::begin`]). Reads do not.

use std::collections::BTreeSet;
use std::fmt;

use roomdb_common::{Error, Result, Vfs};

use crate::engine::Engine;
use crate::node::{Node, split_internal, split_leaf};
use crate::pager::{PageId, check_page_size};

/// An ordered key-value store on one database, with its log and control file beside it.
pub struct BTree<V: Vfs> {
    eng: Engine<V::File>,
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
        })
    }

    /// Opens an existing database and recovers it if needed. The page size comes from the file.
    pub fn open(vfs: &V, path: &str, cache_pages: usize) -> Result<Self> {
        let [data, wal, ctl] = companion_names(path);
        let data = vfs.open(&data)?;
        let wal = vfs.open(&wal)?;
        let ctl = vfs.open(&ctl)?;
        Ok(Self {
            eng: Engine::open(data, wal, ctl, cache_pages)?,
        })
    }

    /// Starts a write transaction. Only one may be open at a time.
    pub fn begin(&mut self) -> Result<()> {
        self.eng.begin()
    }

    /// Commits the open transaction. Returns once its changes are durable.
    pub fn commit(&mut self) -> Result<()> {
        self.eng.commit()
    }

    /// Undoes the open transaction's changes.
    pub fn rollback(&mut self) -> Result<()> {
        self.eng.rollback()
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

    /// Returns the value stored under `key`, if any.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut id = self.eng.header().root;
        loop {
            match self.load(id)? {
                Node::Leaf { keys, values } => {
                    return Ok(keys
                        .binary_search_by(|k| k.as_slice().cmp(key))
                        .ok()
                        .map(|i| values[i].clone()));
                }
                Node::Internal { seps, children } => {
                    id = children[seps.partition_point(|s| s.as_slice() <= key)];
                }
            }
        }
    }

    /// Inserts `key`, or replaces its value if it already exists. Needs a transaction.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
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
        let root = self.eng.header().root;
        if let Some(split) = self.insert_at(root, key, value)? {
            let new_root = self.eng.allocate()?;
            let node = Node::Internal {
                seps: vec![split.sep],
                children: vec![root, split.right],
            };
            self.eng.write(new_root, node.encode(self.page_size()))?;
            self.eng.set_root(new_root)?;
        }
        Ok(())
    }

    /// Removes `key`. Returns whether it was present. Needs a transaction if it is present.
    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        let root = self.eng.header().root;
        let removal = self.delete_at(root, key)?;
        if !removal.found {
            return Ok(false);
        }
        if removal.empty {
            // The root freed itself. The tree still needs a root, so start a fresh empty leaf.
            let id = self.eng.allocate()?;
            let leaf = Node::Leaf {
                keys: Vec::new(),
                values: Vec::new(),
            };
            self.eng.write(id, leaf.encode(self.page_size()))?;
            self.eng.set_root(id)?;
        }
        self.collapse_root()?;
        Ok(true)
    }

    /// Every entry, in key order. Intended for tests and tools; reads the whole tree.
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

    fn load(&mut self, id: PageId) -> Result<Node> {
        Node::decode(&self.eng.read(id)?)
    }

    fn insert_at(&mut self, id: PageId, key: &[u8], value: &[u8]) -> Result<Option<Split>> {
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
                self.store_leaf(id, keys, values)
            }
            Node::Internal {
                mut seps,
                mut children,
            } => {
                let idx = seps.partition_point(|s| s.as_slice() <= key);
                let Some(split) = self.insert_at(children[idx], key, value)? else {
                    return Ok(None);
                };
                seps.insert(idx, split.sep);
                children.insert(idx + 1, split.right);
                self.store_internal(id, seps, children)
            }
        }
    }

    fn store_leaf(
        &mut self,
        id: PageId,
        mut keys: Vec<Vec<u8>>,
        mut values: Vec<Vec<u8>>,
    ) -> Result<Option<Split>> {
        let page_size = self.page_size();
        if Node::leaf_len(&keys, &values) <= page_size {
            self.eng
                .write(id, Node::Leaf { keys, values }.encode(page_size))?;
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
        let right = self.eng.allocate()?;
        self.eng
            .write(id, Node::Leaf { keys, values }.encode(page_size))?;
        self.eng.write(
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
        id: PageId,
        mut seps: Vec<Vec<u8>>,
        mut children: Vec<PageId>,
    ) -> Result<Option<Split>> {
        let page_size = self.page_size();
        if Node::internal_len(&seps) <= page_size {
            self.eng
                .write(id, Node::Internal { seps, children }.encode(page_size))?;
            return Ok(None);
        }
        let sizes: Vec<usize> = seps.iter().map(|s| Node::sep_entry_len(s)).collect();
        let m = split_internal(&sizes, page_size)?;
        let mut right_seps = seps.split_off(m);
        let promoted = right_seps.remove(0);
        let right_children = children.split_off(m + 1);
        let right = self.eng.allocate()?;
        self.eng
            .write(id, Node::Internal { seps, children }.encode(page_size))?;
        self.eng.write(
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

    fn delete_at(&mut self, id: PageId, key: &[u8]) -> Result<Removal> {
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
                    self.eng.free(id)?;
                    return Ok(Removal {
                        found: true,
                        empty: true,
                    });
                }
                let page_size = self.page_size();
                self.eng
                    .write(id, Node::Leaf { keys, values }.encode(page_size))?;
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
                let removal = self.delete_at(children[idx], key)?;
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
                    self.eng.free(id)?;
                    return Ok(Removal {
                        found: true,
                        empty: true,
                    });
                }
                let page_size = self.page_size();
                self.eng
                    .write(id, Node::Internal { seps, children }.encode(page_size))?;
                Ok(Removal {
                    found: true,
                    empty: false,
                })
            }
        }
    }

    /// Replaces an internal root that has a single child with that child.
    fn collapse_root(&mut self) -> Result<()> {
        loop {
            let root = self.eng.header().root;
            match self.load(root)? {
                Node::Internal { children, .. } if children.len() == 1 => {
                    self.eng.free(root)?;
                    self.eng.set_root(children[0])?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn collect(&mut self, id: PageId, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        match self.load(id)? {
            Node::Leaf { keys, values } => out.extend(keys.into_iter().zip(values)),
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
            Node::Leaf { keys, .. } => {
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
