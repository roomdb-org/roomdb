//! Feeds arbitrary bytes to the write-ahead log reader in `roomdb-storage` as a whole log file.
//! The first byte is a control byte: its lowest bit makes the target write valid frame CRC32C
//! values before the scan, so records are decoded and not only checksum-rejected. The rest of
//! the input is the log file. The scan is recovery's `Wal::open`, and the target also checks
//! that `read_range` agrees with it. Then it reads the records one at a time, through `Wal::read`
//! and `Wal::record_in`, and checks that they agree with the scan. A damaged frame length must be
//! refused before any allocation. Any error result is fine; a panic is a bug.

#![no_main]

use libfuzzer_sys::fuzz_target;
use roomdb_storage::fuzz_hooks::{read_records_singly, scan_log, seal_log};

const SEAL: u8 = 0x01;

fuzz_target!(|data: &[u8]| {
    let Some((&control, body)) = data.split_first() else {
        return;
    };
    let mut log = body.to_vec();
    if control & SEAL != 0 {
        seal_log(&mut log);
    }
    let _ = scan_log(&log);
    let _ = read_records_singly(&log);
});
