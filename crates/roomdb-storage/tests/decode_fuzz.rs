//! Stable form of the `page` and `wal` fuzz targets in `fuzz/`. Arbitrary bytes go to the page
//! decoder and to the log reader, which must return errors and never panic. The `*_target`
//! helpers repeat the bodies of the fuzz targets, which cannot be imported from here. The file
//! also replays an input the `wal` target crashed on. It needs the `fuzzing` feature, which this
//! crate's dev-dependencies turn on.

use proptest::prelude::*;
use roomdb_storage::fuzz_hooks::{decode_page, read_records_singly, scan_log, seal_log, seal_page};

const PAGE_SIZES: [usize; 5] = [4096, 8192, 16384, 32768, 65536];
const PAGE_SEAL: u8 = 0x80;
const LOG_SEAL: u8 = 0x01;

/// The `page` target, on one input.
fn page_target(data: &[u8]) {
    let Some((&control, body)) = data.split_first() else {
        return;
    };
    let size = PAGE_SIZES[usize::from(control & !PAGE_SEAL) % PAGE_SIZES.len()];
    let mut page = vec![0u8; size];
    let n = body.len().min(size);
    page[..n].copy_from_slice(&body[..n]);
    if control & PAGE_SEAL != 0 {
        let _ = seal_page(&mut page);
    }
    let _ = decode_page(&page);
}

/// The `wal` target, on one input.
fn wal_target(data: &[u8]) {
    let Some((&control, body)) = data.split_first() else {
        return;
    };
    let mut log = body.to_vec();
    if control & LOG_SEAL != 0 {
        seal_log(&mut log);
    }
    let _ = scan_log(&log);
    let _ = read_records_singly(&log);
}

/// A page whose header and entry count look like a node, with a random body, at a random
/// page size. Sealed in about half the cases, so the node parser runs.
fn node_shaped_page() -> impl Strategy<Value = Vec<u8>> {
    (
        prop::sample::select(vec![0u8, 1, 2, 3, 9]),
        any::<u64>(),
        0u16..8,
        prop::collection::vec(any::<u8>(), 0..512),
        0usize..PAGE_SIZES.len(),
        any::<bool>(),
    )
        .prop_map(|(kind, lsn, count, body, size_index, seal)| {
            let mut page = vec![kind, 0, 0, 0, 0, 0, 0, 0];
            page.extend_from_slice(&lsn.to_le_bytes());
            page.extend_from_slice(&count.to_le_bytes());
            page.extend_from_slice(&body);
            let mut image = vec![0u8; PAGE_SIZES[size_index]];
            image[..page.len()].copy_from_slice(&page);
            if seal {
                seal_page(&mut image).expect("generated page has a valid size");
            }
            image
        })
}

/// Payloads of well-formed `Begin`, `Commit` and `Op` records, encoded as `Record::encode` in
/// `wal.rs` does. Random payloads rarely decode, so the scan would stop before the LSN
/// arithmetic; these reach it.
fn record_payload() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        any::<u64>().prop_map(|txn| {
            let mut p = vec![7];
            p.extend_from_slice(&txn.to_le_bytes());
            p
        }),
        (any::<u64>(), any::<u64>()).prop_map(|(txn, prev)| {
            let mut p = vec![4];
            p.extend_from_slice(&txn.to_le_bytes());
            p.extend_from_slice(&prev.to_le_bytes());
            p
        }),
        (
            any::<u64>(),
            any::<u64>(),
            prop::collection::vec(any::<u8>(), 0..16),
            prop::option::of(prop::collection::vec(any::<u8>(), 0..16)),
        )
            .prop_map(|(txn, prev, key, old)| {
                let mut p = vec![8];
                p.extend_from_slice(&txn.to_le_bytes());
                p.extend_from_slice(&prev.to_le_bytes());
                p.extend_from_slice(&(key.len() as u32).to_le_bytes());
                p.extend_from_slice(&key);
                match old {
                    None => p.push(0),
                    Some(v) => {
                        p.push(1);
                        p.extend_from_slice(&(v.len() as u32).to_le_bytes());
                        p.extend_from_slice(&v);
                    }
                }
                p
            }),
    ]
}

/// A log file with a header, a base LSN that is often near u64::MAX, and frames that are
/// mostly well-formed records, with some random payloads. Frames carry valid checksums.
fn framed_log() -> impl Strategy<Value = Vec<u8>> {
    (
        prop_oneof![Just(1u64), any::<u64>(), (u64::MAX - 64)..=u64::MAX],
        prop::collection::vec(
            prop_oneof![
                4 => record_payload(),
                1 => prop::collection::vec(any::<u8>(), 1..48),
            ],
            0..8,
        ),
    )
        .prop_map(|(base, payloads)| {
            let mut log = b"ROOMWAL1".to_vec();
            log.extend_from_slice(&base.to_le_bytes());
            log.resize(64, 0);
            for payload in payloads {
                log.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                log.extend_from_slice(&[0; 4]);
                log.extend_from_slice(&payload);
            }
            seal_log(&mut log);
            log
        })
}

/// The input the `wal` target crashed on, as the fuzzer wrote it (artifact
/// `crash-31e80ef28e6d66b576c441092341dff4da9b3734`). The first byte is the control byte, which
/// seals the frames. The header's base LSN is 0xFFFF_FFFF_FFFF_FFFC, and the first frame is a
/// valid `Begin` record. Its LSN plus its length overflowed `u64` in `Wal::open`.
const WAL_BASE_OVERFLOW: &[u8] = &[
    0x01, 0x52, 0x4f, 0x4f, 0x4d, 0x57, 0x41, 0x4c, 0x31, 0xfc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0xfe, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2b, 0x06, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x2d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x04, 0x00, 0x00,
    0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x2b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x45, 0x06, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e,
    0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e,
    0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e,
    0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x3e, 0x01, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xfe, 0x60, 0x00,
    0x19, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x2b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x61,
];

#[test]
fn wal_crash_input_with_base_near_max_is_refused() {
    wal_target(WAL_BASE_OVERFLOW);
    let mut log = WAL_BASE_OVERFLOW[1..].to_vec();
    seal_log(&mut log);
    assert!(scan_log(&log).is_err());
}

/// The `corrupt-huge-length.bin` seed: a log with no seal, whose first frame claims a length of
/// 0xFFFF_FFF0 bytes and holds nine. The scan stops at that frame. The single-record read must
/// refuse the length before it allocates for it.
#[test]
fn wal_huge_frame_length_seed_is_refused_without_records() {
    let mut image = vec![0x00];
    image.extend_from_slice(b"ROOMWAL1");
    image.extend_from_slice(&1u64.to_le_bytes());
    image.resize(1 + 64, 0);
    image.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    image.extend_from_slice(&[0; 4]);
    image.extend_from_slice(&[7, 5, 0, 0, 0, 0, 0, 0, 0]);
    wal_target(&image);
    assert_eq!(scan_log(&image[1..]).unwrap(), 0);
}

#[test]
fn well_formed_leaf_page_decodes_and_bad_checksum_is_refused() {
    let mut leaf = vec![0u8; 4096];
    leaf[0] = 1;
    leaf[8..16].copy_from_slice(&5u64.to_le_bytes());
    leaf[16..18].copy_from_slice(&1u16.to_le_bytes());
    leaf[18..20].copy_from_slice(&1u16.to_le_bytes());
    leaf[20] = b'a';
    leaf[21..23].copy_from_slice(&3u16.to_le_bytes());
    leaf[23..26].copy_from_slice(b"one");
    seal_page(&mut leaf).unwrap();
    decode_page(&leaf).unwrap();
    leaf[4] ^= 0xff;
    assert!(decode_page(&leaf).is_err());
}

#[test]
fn well_formed_log_scans_one_record() {
    let mut log = b"ROOMWAL1".to_vec();
    log.extend_from_slice(&1u64.to_le_bytes());
    log.resize(64, 0);
    log.extend_from_slice(&9u32.to_le_bytes());
    log.extend_from_slice(&[0; 4]);
    log.extend_from_slice(&[7, 1, 0, 0, 0, 0, 0, 0, 0]);
    seal_log(&mut log);
    assert_eq!(scan_log(&log).unwrap(), 1);
}

proptest! {
    #[test]
    fn page_decoder_never_panics_on_bytes(data in prop::collection::vec(any::<u8>(), 0..=8192)) {
        page_target(&data);
    }

    #[test]
    fn page_decoder_never_panics_on_node_shaped_pages(image in node_shaped_page()) {
        let _ = decode_page(&image);
    }

    #[test]
    fn log_reader_never_panics_on_bytes(data in prop::collection::vec(any::<u8>(), 0..=4096)) {
        wal_target(&data);
    }

    #[test]
    fn log_reader_never_panics_on_framed_logs(
        mut log in framed_log(),
        at in any::<usize>(),
        byte in any::<u8>(),
    ) {
        // One damaged byte: a checksum, length or record byte.
        let i = at % log.len();
        log[i] = byte;
        let _ = scan_log(&log);
    }
}
