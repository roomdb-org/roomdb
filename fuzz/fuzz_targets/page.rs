//! Feeds arbitrary bytes to the page decoder in `roomdb-storage`. The first byte is a control
//! byte: its low bits pick the page size (4 KiB to 64 KiB, the range `Pager` accepts), and its
//! top bit makes the target write a valid CRC32C before decoding, so the node parser runs and
//! not only the checksum check. The rest of the input is the page, zero-padded to that size.
//! Any result is fine; a panic is a bug.

#![no_main]

use libfuzzer_sys::fuzz_target;
use roomdb_storage::fuzz_hooks::{decode_page, seal_page};

const PAGE_SIZES: [usize; 5] = [4096, 8192, 16384, 32768, 65536];
const SEAL: u8 = 0x80;

fuzz_target!(|data: &[u8]| {
    let Some((&control, body)) = data.split_first() else {
        return;
    };
    let size = PAGE_SIZES[usize::from(control & !SEAL) % PAGE_SIZES.len()];
    let mut page = vec![0u8; size];
    let n = body.len().min(size);
    page[..n].copy_from_slice(&body[..n]);
    if control & SEAL != 0 {
        let _ = seal_page(&mut page);
    }
    let _ = decode_page(&page);
});
