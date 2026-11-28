//! Tests for `Wal` reads. Every frame read goes through `read_frame_head`, which must check a
//! damaged length against the bytes left in the log before a payload buffer is allocated. Both
//! `read_frame_at` (single records) and `read_range` (a span of records) use it.

use roomdb_common::{Error, Vfs, VfsFile};
use roomdb_sim::SimVfs;

use super::{HEADER_LEN, Record, Wal};

/// The log file type of a simulated file system.
type Log = <SimVfs as Vfs>::File;

/// Second handles to the log files `log_files` created. A sync goes through these, as the group's
/// leader's does.
fn syncs(vfs: &SimVfs) -> [Log; 2] {
    [vfs.open("log-a").unwrap(), vfs.open("log-b").unwrap()]
}

/// A log image: a header naming `base`, then one frame with the given length and checksum
/// fields, then `payload`.
fn image(base: u64, len: u32, crc: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = b"ROOMWAL1".to_vec();
    bytes.extend_from_slice(&base.to_le_bytes());
    bytes.resize(HEADER_LEN as usize, 0);
    bytes.extend_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

/// The payload of a `Begin` record for `txn`: its tag and the transaction id.
fn begin_payload(txn: u64) -> Vec<u8> {
    let mut payload = vec![7];
    payload.extend_from_slice(&txn.to_le_bytes());
    payload
}

/// Writes `bytes` to a new file `log-a` and returns it with an empty `log-b`, the two log
/// files a `Wal` takes.
fn log_files(vfs: &SimVfs, bytes: &[u8]) -> [Log; 2] {
    let mut first = vfs.create("log-a").unwrap();
    first.write_at(bytes, 0).unwrap();
    let second = vfs.create("log-b").unwrap();
    [first, second]
}

#[test]
fn read_range_refuses_a_length_near_4_gib_before_allocating() {
    // The span end is set so the frame passes the `until` check. The frame claims about 4 GiB
    // but holds nine bytes, so the file-size check must refuse it as corrupt.
    let vfs = SimVfs::new();
    let len = 0xFFFF_FFF0u32;
    let bytes = image(1, len, 0, &begin_payload(5));
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let until = 1 + 8 + u64::from(len);
    let err = wal.read_range(1, until).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn read_range_refuses_a_short_file_as_corrupt() {
    // A frame of 16 MiB, but the file holds nine payload bytes. Before the file-size check,
    // the read allocated 16 MiB and then failed with an I/O error. It must now be corrupt.
    let vfs = SimVfs::new();
    let len = 0x0100_0000u32;
    let payload = begin_payload(5);
    let bytes = image(1, len, crc32c::crc32c(&payload), &payload);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let until = 1 + 8 + u64::from(len);
    let err = wal.read_range(1, until).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn read_range_refuses_a_frame_header_cut_short() {
    // Two bytes of the eight-byte frame header are in the file.
    let vfs = SimVfs::new();
    let mut bytes = image(1, 0, 0, &[]);
    bytes.truncate(HEADER_LEN as usize + 2);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let err = wal.read_range(1, 1 + 8).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn read_range_accepts_a_length_equal_to_the_remaining_bytes() {
    let vfs = SimVfs::new();
    let payload = begin_payload(5);
    let len = payload.len() as u32;
    let bytes = image(1, len, crc32c::crc32c(&payload), &payload);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let until = 1 + 8 + u64::from(len);
    assert_eq!(
        wal.read_range(1, until).unwrap(),
        vec![(1, Record::Begin { txn: 5 })]
    );
}

#[test]
fn read_range_reads_two_frames_in_order() {
    // The happy path over more than one frame: each frame's length must step the offset to
    // the next frame, and the span end is the end of the second frame.
    let vfs = SimVfs::new();
    let first = begin_payload(5);
    let second = begin_payload(6);
    let mut bytes = image(1, first.len() as u32, crc32c::crc32c(&first), &first);
    bytes.extend_from_slice(&(second.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32c::crc32c(&second).to_le_bytes());
    bytes.extend_from_slice(&second);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let until = 1 + (8 + first.len() as u64) + (8 + second.len() as u64);
    assert_eq!(
        wal.read_range(1, until).unwrap(),
        vec![
            (1, Record::Begin { txn: 5 }),
            (1 + 8 + first.len() as u64, Record::Begin { txn: 6 }),
        ]
    );
}

#[test]
fn record_in_refuses_a_length_near_4_gib_before_allocating() {
    // The frame claims about 4 GiB but holds nine bytes. The read must refuse it as corrupt,
    // not allocate the claimed length and then fail with an I/O error.
    let vfs = SimVfs::new();
    let bytes = image(1, 0xFFFF_FFF0, 0, &begin_payload(5));
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let err = wal.record_in(0, 1).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn read_refuses_a_length_damaged_after_open() {
    // The scan accepts the frame, then one of its length bytes is damaged through a second
    // handle, as a bit flip on disk would. The single-record read must refuse it.
    let vfs = SimVfs::new();
    let payload = begin_payload(5);
    let bytes = image(1, payload.len() as u32, crc32c::crc32c(&payload), &payload);
    let (mut wal, records) = Wal::open(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    assert_eq!(records, vec![(1, Record::Begin { txn: 5 })]);

    let mut damaged = vfs.open("log-a").unwrap();
    damaged
        .write_at(&0xFFFF_FFF0u32.to_le_bytes(), HEADER_LEN)
        .unwrap();
    let err = wal.read(1).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn record_in_accepts_a_length_equal_to_the_remaining_bytes() {
    let vfs = SimVfs::new();
    let payload = begin_payload(5);
    let bytes = image(1, payload.len() as u32, crc32c::crc32c(&payload), &payload);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    assert_eq!(wal.record_in(0, 1).unwrap(), Record::Begin { txn: 5 });
}

#[test]
fn record_in_refuses_a_length_one_past_the_remaining_bytes() {
    let vfs = SimVfs::new();
    let payload = begin_payload(5);
    let len = payload.len() as u32 + 1;
    let bytes = image(1, len, crc32c::crc32c(&payload), &payload);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let err = wal.record_in(0, 1).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn record_in_refuses_a_frame_header_cut_short() {
    // Two bytes of the eight-byte frame header are in the file.
    let vfs = SimVfs::new();
    let mut bytes = image(1, 0, 0, &[]);
    bytes.truncate(HEADER_LEN as usize + 2);
    let wal = Wal::open_reader(log_files(&vfs, &bytes), syncs(&vfs), 0).unwrap();
    let err = wal.record_in(0, 1).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "got {err:?}");
}
