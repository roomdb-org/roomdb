//! Byte-level entry points for the `page` and `wal` fuzz targets and for
//! `tests/decode_fuzz.rs`. Each takes raw bytes and returns an error for input it refuses. A
//! panic is a bug. The module exists only with the `fuzzing` feature, so the public API of the
//! crate does not change.

use roomdb_common::{Result, Vfs, VfsFile};
use roomdb_sim::SimVfs;

use crate::node::Node;
use crate::pager::{check_page_size, checksum_ok, corrupt, le32, stamp};
use crate::wal::{HEADER_LEN, Wal};

/// The page size a byte slice would have. Slices that do not fit a `u32` map to 0, which is
/// refused as a page size.
fn page_size_of(image: &[u8]) -> u32 {
    u32::try_from(image.len()).unwrap_or(0)
}

/// Decodes one page image the way `Pager::read` does: checks its size and its CRC32C, then
/// parses its node. `image` must be a whole page.
pub fn decode_page(image: &[u8]) -> Result<()> {
    check_page_size(page_size_of(image))?;
    if !checksum_ok(image) {
        return Err(corrupt("page: checksum mismatch"));
    }
    Node::decode(image).map(|_| ())
}

/// Writes the CRC32C of a page image in place, as a checkpoint does before a page goes out.
/// Lets a fuzzer reach the node parser behind the checksum. `image` must be a whole page.
pub fn seal_page(image: &mut [u8]) -> Result<()> {
    check_page_size(page_size_of(image))?;
    stamp(image);
    Ok(())
}

/// Scans a log file image the way recovery does, then reads the same range back with
/// `read_range`. Returns the number of records found. Panics if the two reads disagree, since
/// that is a bug in the log reader.
pub fn scan_log(bytes: &[u8]) -> Result<usize> {
    let vfs = SimVfs::new();
    let mut first = vfs.create("log-a")?;
    first.write_at(bytes, 0)?;
    let second = vfs.create("log-b")?;
    let (wal, records) = Wal::open([first, second], 0)?;
    let reread = wal.read_range(wal.base(), wal.end())?;
    assert_eq!(
        reread, records,
        "log range read disagrees with the recovery scan"
    );
    Ok(records.len())
}

/// Rewrites the CRC32C of each complete frame after the log header, so a scan reaches the
/// records behind the checksum. Stops at the first frame whose length does not fit.
pub fn seal_log(bytes: &mut [u8]) {
    let mut offset = HEADER_LEN as usize;
    while offset + 8 <= bytes.len() {
        let len = le32(&bytes[offset..]) as usize;
        let end = offset + 8 + len;
        if len == 0 || end > bytes.len() {
            break;
        }
        let crc = crc32c::crc32c(&bytes[offset + 8..end]);
        bytes[offset + 4..offset + 8].copy_from_slice(&crc.to_le_bytes());
        offset = end;
    }
}
