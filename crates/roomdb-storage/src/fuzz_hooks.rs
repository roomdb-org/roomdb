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
    let syncs = [vfs.open("log-a")?, vfs.open("log-b")?];
    let (wal, records) = Wal::open([first, second], syncs, 0)?;
    let reread = wal.read_range(wal.base(), wal.end())?;
    assert_eq!(
        reread, records,
        "log range read disagrees with the recovery scan"
    );
    Ok(records.len())
}

/// Reads a log image one record at a time through the two single-record paths. `Wal::read`
/// reads each record the scan found. `Wal::record_in` reads the record at the base LSN from a
/// reader that has not scanned, which is how a reader reads a checkpoint. Both reads must agree
/// with the scan, and a record the scan refuses must be refused by `record_in`. Panics on
/// disagreement, as `scan_log` does. Errors from the reads themselves are not returned: a
/// refused read is the expected outcome for damaged input.
pub fn read_records_singly(bytes: &[u8]) -> Result<()> {
    let scan_vfs = SimVfs::new();
    let mut first = scan_vfs.create("log-a")?;
    first.write_at(bytes, 0)?;
    let second = scan_vfs.create("log-b")?;
    let syncs = [scan_vfs.open("log-a")?, scan_vfs.open("log-b")?];
    let scan = Wal::open([first, second], syncs, 0);

    let reader_vfs = SimVfs::new();
    let mut first = reader_vfs.create("log-a")?;
    first.write_at(bytes, 0)?;
    let second = reader_vfs.create("log-b")?;
    let syncs = [reader_vfs.open("log-a")?, reader_vfs.open("log-b")?];
    let reader = Wal::open_reader([first, second], syncs, 0)?;
    let direct = reader.record_in(0, reader.base()).ok();

    // A scan that refuses the log, for example on an overflowing base LSN, has no records to
    // compare with. Its reads are still run above, so a panic or a huge allocation is caught.
    if let Ok((mut wal, records)) = scan {
        for (lsn, record) in &records {
            assert_eq!(
                wal.read(*lsn).ok().as_ref(),
                Some(record),
                "Wal::read disagrees with the recovery scan at LSN {lsn}"
            );
        }
        match records.first() {
            Some((_, first)) => assert_eq!(
                direct.as_ref(),
                Some(first),
                "Wal::record_in disagrees with the recovery scan"
            ),
            None => assert!(
                direct.is_none(),
                "Wal::record_in read a record the scan refused"
            ),
        }
    }
    Ok(())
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
