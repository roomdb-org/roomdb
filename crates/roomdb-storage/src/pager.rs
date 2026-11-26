//! File header, page cache and the single entry point for page writes.
//!
//! Layout: every page has a 16-byte header: `type u8`, reserved, `checksum u32`
//! (CRC32C over bytes 8..page_size), `page_lsn u64` (reserved: always 0 until the
//! WAL lands in M2). Page 0 is the file header; data pages start at 1.

use std::collections::BTreeMap;

use roomdb_common::{Error, Result, VfsFile};

use crate::node::Node;

/// Smallest page size. Also the amount read to discover a file's real page size.
pub const MIN_PAGE_SIZE: u32 = 4096;
/// Largest page size, limited by the 2-byte lengths inside nodes.
pub const MAX_PAGE_SIZE: u32 = 65536;
/// Bytes at the start of every page reserved for the page header.
pub const PAGE_HEADER_LEN: usize = 16;

/// Index of a page in the file. Page 0 is the file header.
pub type PageId = u64;

const MAGIC: &[u8; 8] = b"ROOMDB01";
const FORMAT_VERSION: u32 = 1;
const CHECKSUM_CRC32C: u8 = 1;
const TYPE_HEADER: u8 = 0xF0;
pub(crate) const TYPE_FREE: u8 = 3;

/// Validates a page size: a power of two between [`MIN_PAGE_SIZE`] and [`MAX_PAGE_SIZE`].
pub(crate) fn check_page_size(size: u32) -> Result<usize> {
    if size.is_power_of_two() && (MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&size) {
        Ok(size as usize)
    } else {
        Err(Error::BadPageSize(size))
    }
}

/// The file header, kept in memory and written to page 0 on every sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) page_size: usize,
    pub(crate) root: PageId,
    pub(crate) page_count: u64,
    pub(crate) free_head: PageId,
}

#[derive(Debug)]
struct Frame {
    image: Vec<u8>,
    dirty: bool,
}

#[derive(Debug)]
pub(crate) struct Pager<F: VfsFile> {
    file: F,
    header: Header,
    cache: BTreeMap<PageId, Frame>,
    capacity: usize,
}

impl<F: VfsFile> Pager<F> {
    /// Formats an empty file: header on page 0, an empty root leaf on page 1.
    pub(crate) fn format(file: F, page_size: usize, capacity: usize) -> Result<Self> {
        let mut pager = Pager {
            file,
            header: Header {
                page_size,
                root: 1,
                page_count: 2,
                free_head: 0,
            },
            cache: BTreeMap::new(),
            capacity: capacity.max(2),
        };
        pager.write(
            1,
            Node::Leaf {
                keys: Vec::new(),
                values: Vec::new(),
            }
            .encode(page_size),
        )?;
        pager.sync()?;
        Ok(pager)
    }

    /// Opens an existing file, validating its header.
    pub(crate) fn open(file: F, capacity: usize) -> Result<Self> {
        let header = read_header(&file)?;
        let needed = header.page_count * header.page_size as u64;
        if file.size()? < needed {
            return Err(Error::Corrupt(format!(
                "file is {} bytes but its header describes {needed}",
                file.size()?
            )));
        }
        Ok(Pager {
            file,
            header,
            cache: BTreeMap::new(),
            capacity: capacity.max(2),
        })
    }

    pub(crate) fn header(&self) -> Header {
        self.header
    }

    pub(crate) fn set_root(&mut self, root: PageId) {
        self.header.root = root;
    }

    /// Reads a page image, from the cache if present, otherwise from the file.
    pub(crate) fn read(&mut self, id: PageId) -> Result<Vec<u8>> {
        if let Some(frame) = self.cache.get(&id) {
            return Ok(frame.image.clone());
        }
        if id == 0 || id >= self.header.page_count {
            return Err(Error::Corrupt(format!("page {id} is outside the file")));
        }
        let mut image = vec![0u8; self.header.page_size];
        self.file
            .read_at(&mut image, id * self.header.page_size as u64)?;
        verify(&image, id)?;
        self.insert(
            id,
            Frame {
                image: image.clone(),
                dirty: false,
            },
        )?;
        Ok(image)
    }

    /// The only way a page image changes. The change stays in memory until the
    /// page is evicted or the next [`Pager::sync`]. M2 extends this to append a WAL
    /// record before the image is cached.
    pub(crate) fn write(&mut self, id: PageId, image: Vec<u8>) -> Result<()> {
        if id == 0 || id >= self.header.page_count {
            return Err(Error::Corrupt(format!(
                "write to page {id}, which is not allocated"
            )));
        }
        debug_assert_eq!(image.len(), self.header.page_size);
        self.insert(id, Frame { image, dirty: true })
    }

    /// Returns a page id for new contents, reusing a freed page if one exists.
    pub(crate) fn allocate(&mut self) -> Result<PageId> {
        if self.header.free_head != 0 {
            let id = self.header.free_head;
            let image = self.read(id)?;
            if image[0] != TYPE_FREE {
                return Err(Error::Corrupt(format!(
                    "free list points at live page {id}"
                )));
            }
            self.header.free_head = u64_at(&image, PAGE_HEADER_LEN);
            return Ok(id);
        }
        let id = self.header.page_count;
        self.header.page_count += 1;
        Ok(id)
    }

    /// Puts a page on the free list. The caller must not reference it afterwards.
    pub(crate) fn free(&mut self, id: PageId) -> Result<()> {
        let mut image = vec![0u8; self.header.page_size];
        image[0] = TYPE_FREE;
        image[PAGE_HEADER_LEN..PAGE_HEADER_LEN + 8]
            .copy_from_slice(&self.header.free_head.to_le_bytes());
        self.write(id, image)?;
        self.header.free_head = id;
        Ok(())
    }

    /// Writes every dirty page and the header, then makes them durable.
    pub(crate) fn sync(&mut self) -> Result<()> {
        let dirty: Vec<PageId> = self
            .cache
            .iter()
            .filter(|(_, f)| f.dirty)
            .map(|(id, _)| *id)
            .collect();
        for id in dirty {
            let image = self.cache[&id].image.clone();
            self.flush_image(id, image)?;
            if let Some(frame) = self.cache.get_mut(&id) {
                frame.dirty = false;
            }
        }
        let mut header_image = encode_header(&self.header);
        stamp(&mut header_image);
        self.file.write_at(&header_image, 0)?;
        self.file.sync()?;
        Ok(())
    }

    /// Page ids on the free list, in list order. Used by consistency checks.
    pub(crate) fn free_list(&mut self) -> Result<Vec<PageId>> {
        let mut ids = Vec::new();
        let mut id = self.header.free_head;
        while id != 0 {
            if ids.len() as u64 > self.header.page_count {
                return Err(Error::Corrupt("free list is longer than the file".into()));
            }
            ids.push(id);
            let image = self.read(id)?;
            if image[0] != TYPE_FREE {
                return Err(Error::Corrupt(format!("free list contains live page {id}")));
            }
            id = u64_at(&image, PAGE_HEADER_LEN);
        }
        Ok(ids)
    }

    fn insert(&mut self, id: PageId, frame: Frame) -> Result<()> {
        self.cache.insert(id, frame);
        while self.cache.len() > self.capacity {
            let Some(victim) = self.cache.keys().copied().find(|&k| k != id) else {
                break;
            };
            if self.cache[&victim].dirty {
                let image = self.cache[&victim].image.clone();
                self.flush_image(victim, image)?;
            }
            self.cache.remove(&victim);
        }
        Ok(())
    }

    fn flush_image(&mut self, id: PageId, mut image: Vec<u8>) -> Result<()> {
        let page_lsn = u64_at(&image, 8);
        if page_lsn > self.log_durable_lsn() {
            return Err(Error::Corrupt(format!(
                "page {id} carries LSN {page_lsn}, which is not yet durable in the log"
            )));
        }
        stamp(&mut image);
        self.file
            .write_at(&image, id * self.header.page_size as u64)?;
        Ok(())
    }

    /// M1 has no log, so every page is always safe to write. M2 returns the WAL's durable LSN.
    fn log_durable_lsn(&self) -> u64 {
        u64::MAX
    }
}

fn read_header<F: VfsFile>(file: &F) -> Result<Header> {
    let mut probe = vec![0u8; MIN_PAGE_SIZE as usize];
    file.read_at(&mut probe, 0).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => {
            Error::Corrupt("file is too short to hold a header".into())
        }
        _ => Error::Io(e),
    })?;
    if &probe[16..24] != MAGIC {
        return Err(Error::Corrupt("bad magic: not a RoomDB file".into()));
    }
    let page_size = check_page_size(u32_at(&probe, 28))?;
    let mut image = vec![0u8; page_size];
    file.read_at(&mut image, 0)?;
    verify(&image, 0)?;
    let version = u32_at(&image, 24);
    if version != FORMAT_VERSION {
        return Err(Error::Corrupt(format!(
            "unsupported format version {version}"
        )));
    }
    if image[32] != CHECKSUM_CRC32C || image[0] != TYPE_HEADER {
        return Err(Error::Corrupt(
            "header has an unknown type or checksum".into(),
        ));
    }
    let header = Header {
        page_size,
        root: u64_at(&image, 40),
        page_count: u64_at(&image, 48),
        free_head: u64_at(&image, 56),
    };
    if header.page_count < 2 || header.root == 0 || header.root >= header.page_count {
        return Err(Error::Corrupt("header describes an impossible tree".into()));
    }
    Ok(header)
}

fn encode_header(header: &Header) -> Vec<u8> {
    let mut image = vec![0u8; header.page_size];
    image[0] = TYPE_HEADER;
    image[16..24].copy_from_slice(MAGIC);
    image[24..28].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    image[28..32].copy_from_slice(&(header.page_size as u32).to_le_bytes());
    image[32] = CHECKSUM_CRC32C;
    image[40..48].copy_from_slice(&header.root.to_le_bytes());
    image[48..56].copy_from_slice(&header.page_count.to_le_bytes());
    image[56..64].copy_from_slice(&header.free_head.to_le_bytes());
    image
}

/// Stores the CRC32C of bytes 8.. in the page header.
fn stamp(image: &mut [u8]) {
    let crc = crc32c::crc32c(&image[8..]);
    image[4..8].copy_from_slice(&crc.to_le_bytes());
}

fn verify(image: &[u8], id: PageId) -> Result<()> {
    let stored = u32_at(image, 4);
    if crc32c::crc32c(&image[8..]) != stored {
        return Err(Error::Corrupt(format!("page {id}: checksum mismatch")));
    }
    Ok(())
}

pub(crate) fn u32_at(image: &[u8], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&image[at..at + 4]);
    u32::from_le_bytes(b)
}

pub(crate) fn u64_at(image: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&image[at..at + 8]);
    u64::from_le_bytes(b)
}
