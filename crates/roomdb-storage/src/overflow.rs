//! Overflow chains. A value too large for an inline entry is stored across pages, and the
//! entry holds the first page of the chain (see [`crate::tuple_header::TupleHeader::overflow`]).
//!
//! Each overflow page holds a page header, the next page of the chain (zero at the end), the
//! number of data bytes it holds, and the data. A chain belongs to exactly one stored version,
//! so the B+tree frees it when that version is dropped.

use roomdb_common::{Result, VfsFile};

use crate::engine::{Engine, View};
use crate::pager::{PageId, corrupt, u32_at, u64_at};
use crate::wal::TxnId;

/// Page type of an overflow page.
pub(crate) const TYPE_OVERFLOW: u8 = 5;

/// Where the next page of the chain is stored.
pub(crate) const NEXT_AT: usize = 16;
/// Where the number of data bytes is stored.
pub(crate) const USED_AT: usize = 24;
/// Where the data starts.
pub(crate) const DATA_AT: usize = 28;

/// Data bytes one overflow page holds.
pub(crate) fn capacity(page_size: usize) -> usize {
    page_size - DATA_AT
}

/// Stores `data` in a new chain and returns its first page. `data` must not be empty.
pub(crate) fn write_chain<F: VfsFile>(
    eng: &mut Engine<F>,
    txn: TxnId,
    data: &[u8],
) -> Result<PageId> {
    if data.is_empty() {
        return Err(corrupt("an empty value was sent to an overflow chain"));
    }
    let page_size = eng.header().page_size;
    let pieces: Vec<&[u8]> = data.chunks(capacity(page_size)).collect();
    let mut ids = Vec::with_capacity(pieces.len());
    for _ in &pieces {
        ids.push(eng.allocate(txn)?);
    }
    for (k, piece) in pieces.iter().enumerate() {
        let mut image = vec![0u8; page_size];
        image[0] = TYPE_OVERFLOW;
        let next = ids.get(k + 1).copied().unwrap_or(0);
        image[NEXT_AT..NEXT_AT + 8].copy_from_slice(&next.to_le_bytes());
        image[USED_AT..USED_AT + 4].copy_from_slice(&(piece.len() as u32).to_le_bytes());
        image[DATA_AT..DATA_AT + piece.len()].copy_from_slice(piece);
        eng.write(txn, ids[k], image)?;
    }
    Ok(ids[0])
}

/// The pages of the chain that starts at `first`, in order. Fails on a page of another type,
/// and on a chain longer than the file, which would mean it loops.
pub(crate) fn chain_pages<F: VfsFile>(
    eng: &Engine<F>,
    view: View,
    first: PageId,
) -> Result<Vec<PageId>> {
    let limit = eng.header_at(view)?.page_count;
    let mut pages = Vec::new();
    let mut id = first;
    while id != 0 {
        if pages.len() as u64 >= limit {
            return Err(corrupt("overflow chain is longer than the file"));
        }
        let image = eng.read(id, view)?;
        if image[0] != TYPE_OVERFLOW {
            return Err(corrupt(format!(
                "overflow chain reaches page {id} of another type"
            )));
        }
        pages.push(id);
        id = u64_at(&image, NEXT_AT);
    }
    Ok(pages)
}

/// The value stored in the chain that starts at `first`.
pub(crate) fn read_chain<F: VfsFile>(
    eng: &Engine<F>,
    view: View,
    first: PageId,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    visit_chain(eng, view, first, &mut |data: &[u8]| {
        out.extend_from_slice(data);
        Ok(())
    })?;
    Ok(out)
}

/// The data of an overflow page, checked against its header. Fails on a page of another type, and
/// on a used count that runs past the end of the page.
fn page_data(image: &[u8], id: PageId) -> Result<&[u8]> {
    if image[0] != TYPE_OVERFLOW {
        return Err(corrupt(format!(
            "overflow chain reaches page {id} of another type"
        )));
    }
    let used = u32_at(image, USED_AT) as usize;
    if DATA_AT + used > image.len() {
        return Err(corrupt(format!(
            "overflow page {id} claims more data than fits"
        )));
    }
    Ok(&image[DATA_AT..DATA_AT + used])
}

/// Passes the data of each page of the chain that starts at `first` to `visit`, in chain order. A
/// page is read and checked just before its data is passed on. If a later page is corrupt, the
/// error comes after the data of the earlier pages was passed on. [`visit_checked_chain`] rules
/// that out. If `visit` fails, the walk stops and its error is returned.
pub(crate) fn visit_chain<F: VfsFile>(
    eng: &Engine<F>,
    view: View,
    first: PageId,
    visit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let limit = eng.header_at(view)?.page_count;
    let mut seen = 0u64;
    let mut id = first;
    while id != 0 {
        if seen >= limit {
            return Err(corrupt("overflow chain is longer than the file"));
        }
        seen += 1;
        let image = eng.read(id, view)?;
        visit(page_data(&image, id)?)?;
        id = u64_at(&image, NEXT_AT);
    }
    Ok(())
}

/// Like [`visit_chain`], but the whole chain is checked before `visit` is called for its first
/// page. A corrupt chain therefore fails without passing on any data. Each page is read twice.
pub(crate) fn visit_checked_chain<F: VfsFile>(
    eng: &Engine<F>,
    view: View,
    first: PageId,
    visit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    for id in checked_pages(eng, view, first)? {
        let image = eng.read(id, view)?;
        visit(page_data(&image, id)?)?;
    }
    Ok(())
}

/// The pages of the chain that starts at `first`, each checked by [`page_data`]. Fails on a chain
/// longer than the file, which would mean it loops.
fn checked_pages<F: VfsFile>(eng: &Engine<F>, view: View, first: PageId) -> Result<Vec<PageId>> {
    let limit = eng.header_at(view)?.page_count;
    let mut pages = Vec::new();
    let mut id = first;
    while id != 0 {
        if pages.len() as u64 >= limit {
            return Err(corrupt("overflow chain is longer than the file"));
        }
        let image = eng.read(id, view)?;
        page_data(&image, id)?;
        pages.push(id);
        id = u64_at(&image, NEXT_AT);
    }
    Ok(pages)
}

/// Frees every page of the chain that starts at `first`.
pub(crate) fn free_chain<F: VfsFile>(eng: &mut Engine<F>, txn: TxnId, first: PageId) -> Result<()> {
    for id in chain_pages(eng, View::Current, first)? {
        eng.free(txn, id)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "overflow_tests.rs"]
mod tests;
