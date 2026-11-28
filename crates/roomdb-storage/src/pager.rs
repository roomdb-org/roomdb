//! Page cache and page I/O.
//!
//! Every page has a 16-byte header: `type u8`, reserved, `checksum u32` (CRC32C
//! over bytes 8..page_size), `page_lsn u64` (the LSN of the last log record that
//! changed the page). Page 0 is the file header; data pages start at 1.
//!
//! The pager writes dirty pages only at a checkpoint (no-steal), so the data file
//! always holds one checkpoint's state. Readers in other processes depend on that.
//! A checkpoint makes the log durable before any page goes out (the WAL rule).

use std::cell::RefCell;
use std::collections::BTreeMap;

use roomdb_common::{Error, Result, VfsFile};

use crate::frame::Frame;
use crate::wal::Lsn;

/// Smallest page size. Also the amount read to discover a file's real page size.
pub const MIN_PAGE_SIZE: u32 = 4096;
/// Largest page size, limited by the 2-byte lengths inside nodes.
pub const MAX_PAGE_SIZE: u32 = 65536;
/// Bytes at the start of every page reserved for the page header.
pub const PAGE_HEADER_LEN: usize = 16;

/// Index of a page in the file. Page 0 is the file header.
pub type PageId = u64;

pub(crate) const TYPE_FREE: u8 = 3;

/// Validates a page size: a power of two between [`MIN_PAGE_SIZE`] and [`MAX_PAGE_SIZE`].
pub(crate) fn check_page_size(size: u32) -> Result<usize> {
    if size.is_power_of_two() && (MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&size) {
        Ok(size as usize)
    } else {
        Err(Error::BadPageSize(size))
    }
}

pub(crate) fn corrupt(msg: impl Into<String>) -> Error {
    Error::Corrupt(msg.into())
}

pub(crate) fn le32(bytes: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&bytes[..4]);
    u32::from_le_bytes(b)
}

pub(crate) fn le64(bytes: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(b)
}

pub(crate) fn u32_at(image: &[u8], at: usize) -> u32 {
    le32(&image[at..])
}

pub(crate) fn u64_at(image: &[u8], at: usize) -> u64 {
    le64(&image[at..])
}

/// The LSN recorded in a page image.
pub(crate) fn lsn_of(image: &[u8]) -> Lsn {
    u64_at(image, 8)
}

pub(crate) fn set_lsn(image: &mut [u8], lsn: Lsn) {
    image[8..16].copy_from_slice(&lsn.to_le_bytes());
}

/// Whether the stored checksum matches the page contents.
pub(crate) fn checksum_ok(image: &[u8]) -> bool {
    u32_at(image, 4) == crc32c::crc32c(&image[8..])
}

/// Writes the checksum into a page image just before it goes to disk.
pub(crate) fn stamp(image: &mut [u8]) {
    let crc = crc32c::crc32c(&image[8..]);
    image[4..8].copy_from_slice(&crc.to_le_bytes());
}

#[derive(Debug)]
pub(crate) struct Pager<F: VfsFile> {
    file: F,
    page_size: usize,
    /// Cached pages. Behind a `RefCell` so that reads, which take `&self`, can install a page
    /// they fetch. No borrow is held across a call back into the tree.
    cache: RefCell<BTreeMap<PageId, Frame>>,
    capacity: usize,
    /// Records below this LSN are durable in the log.
    durable: Lsn,
}

impl<F: VfsFile> Pager<F> {
    pub(crate) fn new(file: F, page_size: usize, capacity: usize, durable: Lsn) -> Self {
        Self {
            file,
            page_size,
            cache: RefCell::new(BTreeMap::new()),
            capacity: capacity.max(2),
            durable,
        }
    }

    /// Records the log's durable LSN, which governs which pages may be written.
    pub(crate) fn set_durable(&mut self, lsn: Lsn) {
        self.durable = lsn;
    }

    /// Reads a page, checking its checksum. Fails if the page is damaged.
    pub(crate) fn read(&self, id: PageId) -> Result<Vec<u8>> {
        if let Some(image) = self.cached(id) {
            return Ok(image);
        }
        let mut image = vec![0u8; self.page_size];
        self.file
            .read_at(&mut image, id * self.page_size as u64)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => {
                    corrupt(format!("page {id} is beyond the end of the file"))
                }
                _ => Error::Io(e),
            })?;
        if !checksum_ok(&image) {
            return Err(corrupt(format!("page {id}: checksum mismatch")));
        }
        self.install(id, image.clone(), false)?;
        Ok(image)
    }

    /// Reads a page without checking it. Returns the image and whether its checksum
    /// holds. Recovery uses this to find torn pages. A page past the end of the
    /// file reads as zeros and is reported invalid.
    pub(crate) fn read_raw(&self, id: PageId) -> Result<(Vec<u8>, bool)> {
        if let Some(image) = self.cached(id) {
            return Ok((image, true));
        }
        let offset = id * self.page_size as u64;
        if offset + self.page_size as u64 > self.file.size()? {
            return Ok((vec![0u8; self.page_size], false));
        }
        let mut image = vec![0u8; self.page_size];
        self.file.read_at(&mut image, offset)?;
        let valid = checksum_ok(&image);
        Ok((image, valid))
    }

    /// A copy of the cached image of page `id`, if the cache holds it.
    fn cached(&self, id: PageId) -> Option<Vec<u8>> {
        self.cache
            .borrow()
            .get(&id)
            .map(|frame| frame.image.clone())
    }

    /// Puts a page image in the cache, evicting others if the cache is over capacity.
    pub(crate) fn install(&self, id: PageId, image: Vec<u8>, dirty: bool) -> Result<()> {
        self.cache.borrow_mut().insert(id, Frame { image, dirty });
        self.evict(Some(id))
    }

    /// Shrinks the cache to its capacity, writing out pages that may be written now.
    pub(crate) fn trim(&mut self) -> Result<()> {
        self.evict(None)
    }

    /// Writes every dirty page. Every change must already be durable in the log.
    pub(crate) fn flush_all(&mut self) -> Result<()> {
        let dirty: Vec<PageId> = self
            .cache
            .borrow()
            .iter()
            .filter(|(_, f)| f.dirty)
            .map(|(&id, _)| id)
            .collect();
        for id in dirty {
            let image = self.cache.borrow()[&id].image.clone();
            self.flush_image(id, image)?;
            if let Some(frame) = self.cache.borrow_mut().get_mut(&id) {
                frame.dirty = false;
            }
        }
        Ok(())
    }

    /// Makes data-file writes durable.
    pub(crate) fn sync_data(&mut self) -> Result<()> {
        self.file.sync()?;
        Ok(())
    }

    /// Cuts the data file to `pages` pages and drops the cached pages past the cut. A page past
    /// the cut must be clean: its last change is in the data file already. The caller makes the
    /// change that removes these pages durable in the log before it calls this.
    pub(crate) fn truncate(&mut self, pages: u64) -> Result<()> {
        let mut cache = self.cache.borrow_mut();
        let gone: Vec<PageId> = cache.range(pages..).map(|(&id, _)| id).collect();
        for id in gone {
            if cache[&id].dirty {
                return Err(corrupt(format!(
                    "page {id} is dirty past the new end of the file"
                )));
            }
            cache.remove(&id);
        }
        drop(cache);
        self.file.set_len(pages * self.page_size as u64)?;
        self.file.sync()?;
        Ok(())
    }

    /// Cuts the data file to `pages` pages when it is longer than that. Never extends it. The
    /// same rule as [`Pager::truncate`] applies to the pages cut.
    pub(crate) fn shrink_to(&mut self, pages: u64) -> Result<()> {
        if self.file.size()? > pages * self.page_size as u64 {
            self.truncate(pages)?;
        }
        Ok(())
    }

    /// Drops clean pages until the cache fits. Dirty pages stay: they reach the data
    /// file only at a checkpoint, so the data file always holds one checkpoint's state,
    /// which readers rely on (no-steal).
    fn evict(&self, keep: Option<PageId>) -> Result<()> {
        let mut cache = self.cache.borrow_mut();
        while cache.len() > self.capacity {
            let victim = cache
                .iter()
                .find(|(id, f)| Some(**id) != keep && !f.dirty)
                .map(|(&id, _)| id);
            let Some(victim) = victim else {
                // Only dirty pages are left. They wait for the next checkpoint.
                break;
            };
            cache.remove(&victim);
        }
        Ok(())
    }

    /// Number of pages changed since the last checkpoint.
    pub(crate) fn dirty_count(&self) -> usize {
        self.cache.borrow().values().filter(|f| f.dirty).count()
    }

    /// Cache capacity in pages.
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Reads a page the way a reader without the cache does. Returns `None` when the
    /// bytes fail their checksum, which means a checkpoint is writing the page right
    /// now (or it is damaged). A page the file does not hold yet reads as zeros, which
    /// is its state before any change.
    /// Bytes per page.
    pub(crate) fn page_size(&self) -> usize {
        self.page_size
    }

    pub(crate) fn read_stable(&self, id: PageId) -> Result<Option<Vec<u8>>> {
        let (image, valid) = self.read_raw(id)?;
        if valid {
            return Ok(Some(image));
        }
        let offset = id * self.page_size as u64;
        if offset + self.page_size as u64 > self.file.size()? {
            return Ok(Some(vec![0u8; self.page_size]));
        }
        Ok(None)
    }

    fn flush_image(&mut self, id: PageId, mut image: Vec<u8>) -> Result<()> {
        if lsn_of(&image) >= self.durable {
            return Err(corrupt(format!(
                "WAL rule: page {id} is ahead of the durable log"
            )));
        }
        stamp(&mut image);
        self.file.write_at(&image, id * self.page_size as u64)?;
        Ok(())
    }
}
