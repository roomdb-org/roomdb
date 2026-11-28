//! Feeds arbitrary bytes to `roomdb_sql::parse`. Input that is not UTF-8 is skipped, since
//! `parse` takes a `&str`. Any result is fine; a panic is a bug.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(sql) = std::str::from_utf8(data) {
        let _ = roomdb_sql::parse(sql);
    }
});
