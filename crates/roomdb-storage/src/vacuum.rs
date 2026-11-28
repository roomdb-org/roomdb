//! Vacuum: moves the in-use pages at the end of the file into the free holes below them, so
//! the file can be cut short. Every reference to a moved page is rewritten in one logged
//! transaction, which commits before anything is cut.
//!
//! The references to page numbers, and where each is rewritten:
//!
//! * the header: `root` and `undo_tail` (in `Engine::set_layout`); `free_head` is rebuilt there too;
//! * internal nodes: each child pointer (rewritten as a node);
//! * leaf entries: the tuple header of each stored version, whose undo pointer names a page
//!   and whose overflow field names a chain's first page (rewritten as a node);
//! * undo records: the same two fields in the tuple header of each record (patched in the page);
//! * undo pages: the `prev` link (patched in the page);
//! * overflow pages: the `next` link (patched in the page);
//! * free pages: the free-list link, rewritten for the new layout.
//!
//! Log records also name pages. They are not rewritten. Recovery redoes from the last
//! checkpoint, and this transaction is undone physically by page id if it never commits. A
//! checkpoint after the commit cuts every record before it, so no later read sees an old page
//! number.

use std::collections::{BTreeMap, BTreeSet};

use roomdb_common::{Result, VfsFile};

use crate::engine::{Engine, TYPE_UNDO, UNDO_HEADER_LEN, UNDO_PTR_SCALE, View};
use crate::node::{Node, TYPE_INTERNAL, TYPE_LEAF};
use crate::overflow::{self, NEXT_AT, TYPE_OVERFLOW};
use crate::pager::{PAGE_HEADER_LEN, PageId, TYPE_FREE, corrupt, u64_at};
use crate::tuple;
use crate::vacuum_stats::VacuumStats;

/// Where a free page's link to the next free page is stored.
const FREE_NEXT_AT: usize = PAGE_HEADER_LEN;
/// Where an undo page's link to the older undo page before it is stored.
const UNDO_PREV_AT: usize = 16;
/// Where the undo pointer sits in a tuple header.
const TUPLE_UNDO_AT: usize = 9;
/// Where the overflow pointer sits in a tuple header.
const TUPLE_OVERFLOW_AT: usize = 17;
/// Bytes in a tuple header.
const TUPLE_HEADER_LEN: usize = 25;

/// Pairs the highest in-use pages with the lowest holes, while the hole is below the page.
/// `holes` is ascending and `movers` is descending. Returns page to hole.
fn plan_moves(holes: &[PageId], movers: &[PageId]) -> BTreeMap<PageId, PageId> {
    let mut moves = BTreeMap::new();
    for (&hole, &page) in holes.iter().zip(movers) {
        if hole >= page {
            break;
        }
        moves.insert(page, hole);
    }
    moves
}

/// The page a reference to `id` names after the vacuum.
fn relocate(moves: &BTreeMap<PageId, PageId>, id: PageId) -> PageId {
    moves.get(&id).copied().unwrap_or(id)
}

/// Rewrites the undo and overflow fields of one stored version in place. The length is kept.
fn relocate_tuple(bytes: &mut [u8], moves: &BTreeMap<PageId, PageId>) -> Result<()> {
    if bytes.len() < TUPLE_HEADER_LEN {
        return Err(corrupt("stored value is shorter than its tuple header"));
    }
    let undo = u64_at(bytes, TUPLE_UNDO_AT);
    if undo != 0 {
        let page = undo / UNDO_PTR_SCALE;
        let at = undo % UNDO_PTR_SCALE;
        let moved = relocate(moves, page) * UNDO_PTR_SCALE + at;
        bytes[TUPLE_UNDO_AT..TUPLE_UNDO_AT + 8].copy_from_slice(&moved.to_le_bytes());
    }
    let overflow = u64_at(bytes, TUPLE_OVERFLOW_AT);
    if overflow != 0 {
        let moved = relocate(moves, overflow);
        bytes[TUPLE_OVERFLOW_AT..TUPLE_OVERFLOW_AT + 8].copy_from_slice(&moved.to_le_bytes());
    }
    Ok(())
}

/// Rewrites one page's references, given its image. Returns the image to write at the page's
/// new location. Pages of any other type are refused: a reachable page must be one of these.
fn relocated_image(
    id: PageId,
    mut image: Vec<u8>,
    moves: &BTreeMap<PageId, PageId>,
    page_size: usize,
) -> Result<Vec<u8>> {
    match image[0] {
        TYPE_INTERNAL => {
            let Node::Internal { seps, children } = Node::decode(&image)? else {
                return Err(corrupt(format!("page {id} is not an internal node")));
            };
            let children = children.into_iter().map(|c| relocate(moves, c)).collect();
            Ok(Node::Internal { seps, children }.encode(page_size))
        }
        TYPE_LEAF => {
            let Node::Leaf { keys, mut values } = Node::decode(&image)? else {
                return Err(corrupt(format!("page {id} is not a leaf")));
            };
            for value in &mut values {
                relocate_tuple(value, moves)?;
            }
            Ok(Node::Leaf { keys, values }.encode(page_size))
        }
        TYPE_UNDO => {
            let prev = u64_at(&image, UNDO_PREV_AT);
            image[UNDO_PREV_AT..UNDO_PREV_AT + 8]
                .copy_from_slice(&relocate(moves, prev).to_le_bytes());
            // Records follow the header back to back. Each one is a 4-byte length and the stored
            // version. A zero length means the rest of the page is unused.
            let mut at = UNDO_HEADER_LEN;
            while at + 4 <= image.len() {
                let len = crate::pager::u32_at(&image, at) as usize;
                if len == 0 {
                    break;
                }
                if at + 4 + len > image.len() {
                    return Err(corrupt(format!(
                        "undo record on page {id} runs past its page"
                    )));
                }
                relocate_tuple(&mut image[at + 4..at + 4 + len], moves)?;
                at += 4 + len;
            }
            Ok(image)
        }
        TYPE_OVERFLOW => {
            let next = u64_at(&image, NEXT_AT);
            image[NEXT_AT..NEXT_AT + 8].copy_from_slice(&relocate(moves, next).to_le_bytes());
            Ok(image)
        }
        other => Err(corrupt(format!(
            "page {id} is reachable but has type {other}"
        ))),
    }
}

/// Moves in-use pages into holes below them and rewrites every reference to a moved page.
/// Holds the engine for one vacuum. See the module comment for the protocol.
pub(crate) struct Vacuum<'a, F: VfsFile> {
    eng: &'a mut Engine<F>,
}

impl<'a, F: VfsFile> Vacuum<'a, F> {
    pub(crate) fn new(eng: &'a mut Engine<F>) -> Self {
        Self { eng }
    }

    /// Runs the vacuum as one transaction and commits it. The caller cuts the file afterwards,
    /// with a checkpoint. Nothing is cut here.
    pub(crate) fn run(&mut self) -> Result<VacuumStats> {
        let before = self.eng.header().page_count;
        let reachable = self.reachable()?;
        let free: BTreeSet<PageId> = self.eng.free_list()?.into_iter().collect();
        let holes: Vec<PageId> = (1..before).filter(|id| !reachable.contains(id)).collect();
        if holes.iter().copied().collect::<BTreeSet<_>>() != free {
            return Err(corrupt("a page is neither reachable nor on the free list"));
        }
        let movers: Vec<PageId> = reachable
            .iter()
            .rev()
            .copied()
            .filter(|&id| id != 0)
            .collect();
        let moves = plan_moves(&holes, &movers);
        let relocated: BTreeSet<PageId> =
            reachable.iter().map(|&id| relocate(&moves, id)).collect();
        // Every page a move frees lies above every page that stays or receives a move, so the
        // count is the highest page still in use, plus one.
        let after = relocated.last().copied().unwrap_or(0) + 1;
        if moves.is_empty() && after == before {
            return Ok(VacuumStats {
                pages_before: before,
                pages_after: before,
                pages_moved: 0,
            });
        }
        let header = self.eng.header();
        let root = relocate(&moves, header.root);
        let undo_tail = relocate(&moves, header.undo_tail);
        let page_size = header.page_size;

        let txn = self.eng.begin()?;
        for &id in reachable.iter().filter(|&&id| id != 0) {
            let image = self.eng.read(id, View::Current)?;
            let image = relocated_image(id, image, &moves, page_size)?;
            self.eng.write(txn, relocate(&moves, id), image)?;
        }
        // Every page below `after` that is not in use is free. Holes below `after` are all taken
        // by moves, so the new free list is usually empty.
        let free_after: Vec<PageId> = (1..after).filter(|id| !relocated.contains(id)).collect();
        for (pos, &id) in free_after.iter().enumerate() {
            let next = free_after.get(pos + 1).copied().unwrap_or(0);
            let mut image = vec![0u8; page_size];
            image[0] = TYPE_FREE;
            image[FREE_NEXT_AT..FREE_NEXT_AT + 8].copy_from_slice(&next.to_le_bytes());
            self.eng.write(txn, id, image)?;
        }
        let free_head = free_after.first().copied().unwrap_or(0);
        self.eng
            .set_layout(txn, root, undo_tail, free_head, after)?;
        self.eng.commit(txn)?;
        Ok(VacuumStats {
            pages_before: before,
            pages_after: after,
            pages_moved: moves.len() as u64,
        })
    }

    /// Every page in use: page 0, the tree, its overflow chains, and the undo chain.
    fn reachable(&mut self) -> Result<BTreeSet<PageId>> {
        let mut set = BTreeSet::new();
        set.insert(0);
        let root = self.eng.header().root;
        self.visit(root, &mut set)?;
        for id in self.eng.undo_pages()? {
            if !set.insert(id) {
                return Err(corrupt(format!("undo page {id} is also in use")));
            }
        }
        Ok(set)
    }

    fn visit(&mut self, id: PageId, set: &mut BTreeSet<PageId>) -> Result<()> {
        if !set.insert(id) {
            return Err(corrupt(format!("page {id} is reached twice")));
        }
        let image = self.eng.read(id, View::Current)?;
        match Node::decode(&image)? {
            Node::Internal { children, .. } => {
                for child in children {
                    self.visit(child, set)?;
                }
            }
            Node::Leaf { values, .. } => {
                for stored in values {
                    self.visit_version(&stored, set)?;
                }
            }
        }
        Ok(())
    }

    /// Adds the overflow chains of one version and of every older version it links to.
    fn visit_version(&mut self, stored: &[u8], set: &mut BTreeSet<PageId>) -> Result<()> {
        let mut bytes = stored.to_vec();
        loop {
            let (header, _) = tuple::decode(&bytes)?;
            if header.overflow != 0 {
                for page in overflow::chain_pages(self.eng, View::Current, header.overflow)? {
                    if !set.insert(page) {
                        return Err(corrupt(format!("overflow page {page} is also in use")));
                    }
                }
            }
            if header.undo == 0 {
                return Ok(());
            }
            bytes = self.eng.read_undo(header.undo, View::Current)?;
        }
    }
}

#[cfg(test)]
#[path = "vacuum_tests.rs"]
mod tests;
