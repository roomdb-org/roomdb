//! Overflow chains. A value too large for an inline entry is stored across pages, and the
//! entry holds the first page of the chain (see [`crate::tuple_header::TupleHeader::overflow`]).
//!
//! Each overflow page holds a page header, the next page of the chain (zero at the end), the
//! number of data bytes it holds, and the data. The first page also holds the total length of the
//! value, which the other pages leave zero. A chain belongs to exactly one stored version, so the
//! B+tree frees it when that version is dropped.
//!
//! A read checks the chain against the recorded total. Every page must hold data, the data must
//! not pass the total, and the chain must end exactly when the total is reached. A chain that
//! ends early, or runs past its total, is corrupt. It is never returned as a shorter value.

use roomdb_common::{Error, Result, VfsFile};

use crate::engine::{Engine, View};
use crate::pager::{PageId, corrupt, u32_at, u64_at};
use crate::wal::TxnId;

/// Page type of an overflow page.
pub(crate) const TYPE_OVERFLOW: u8 = 5;

/// Where the next page of the chain is stored.
pub(crate) const NEXT_AT: usize = 16;
/// Where the number of data bytes is stored.
pub(crate) const USED_AT: usize = 24;
/// Where the total length of the value is stored. Only the first page of a chain holds it.
pub(crate) const TOTAL_AT: usize = 28;
/// Where the data starts.
pub(crate) const DATA_AT: usize = 32;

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
    let total = u32::try_from(data.len()).map_err(|_| Error::ValueTooLarge {
        len: data.len(),
        max: u32::MAX as usize,
    })?;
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
        if k == 0 {
            image[TOTAL_AT..TOTAL_AT + 4].copy_from_slice(&total.to_le_bytes());
        }
        image[DATA_AT..DATA_AT + piece.len()].copy_from_slice(piece);
        eng.write(txn, ids[k], image)?;
    }
    Ok(ids[0])
}

/// The pages of the chain that starts at `first`, in order. Fails on a page of another type,
/// and on a chain longer than the file, which would mean it loops. The length a chain records is
/// not checked here: this is used to free a chain and to check the file, and both need its pages.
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

/// The total length the chain that starts at `first` records. Fails if its first page is not an
/// overflow page.
fn recorded_total<F: VfsFile>(eng: &Engine<F>, view: View, first: PageId) -> Result<u64> {
    let image = eng.read(first, view)?;
    page_data(&image, first)?;
    Ok(u64::from(u32_at(&image, TOTAL_AT)))
}

/// Adds the data of page `id`, `used` bytes, to the `seen` bytes the chain has so far. Fails on a
/// page with no data, which a writer never makes, and on a chain that would pass its `total`.
fn count_bytes(seen: u64, total: u64, id: PageId, used: usize) -> Result<u64> {
    if used == 0 {
        return Err(corrupt(format!("overflow page {id} holds no data")));
    }
    let seen = seen + used as u64;
    if seen > total {
        return Err(corrupt(format!(
            "overflow chain holds more than the {total} bytes it records"
        )));
    }
    Ok(seen)
}

/// Fails unless the chain's data adds up to its recorded total. Called when the chain's last page
/// is reached.
fn check_total(seen: u64, total: u64) -> Result<()> {
    if seen != total {
        return Err(corrupt(format!(
            "overflow chain ends after {seen} of the {total} bytes it records"
        )));
    }
    Ok(())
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
    let total = recorded_total(eng, view, first)?;
    let mut seen_pages = 0u64;
    let mut seen = 0u64;
    let mut id = first;
    while id != 0 {
        if seen_pages >= limit {
            return Err(corrupt("overflow chain is longer than the file"));
        }
        seen_pages += 1;
        let image = eng.read(id, view)?;
        let data = page_data(&image, id)?;
        seen = count_bytes(seen, total, id, data.len())?;
        visit(data)?;
        id = u64_at(&image, NEXT_AT);
    }
    check_total(seen, total)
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

/// The pages of the chain that starts at `first`, each checked by [`page_data`], and whose data
/// adds up to the total the chain records. Fails on a chain longer than the file, which would mean
/// it loops.
fn checked_pages<F: VfsFile>(eng: &Engine<F>, view: View, first: PageId) -> Result<Vec<PageId>> {
    let limit = eng.header_at(view)?.page_count;
    let total = recorded_total(eng, view, first)?;
    let mut pages = Vec::new();
    let mut seen = 0u64;
    let mut id = first;
    while id != 0 {
        if pages.len() as u64 >= limit {
            return Err(corrupt("overflow chain is longer than the file"));
        }
        let image = eng.read(id, view)?;
        let data = page_data(&image, id)?;
        seen = count_bytes(seen, total, id, data.len())?;
        pages.push(id);
        id = u64_at(&image, NEXT_AT);
    }
    check_total(seen, total)?;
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
