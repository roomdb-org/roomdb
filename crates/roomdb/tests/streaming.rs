//! Streaming reads through the public API: `get_chunks` on a transaction and on a snapshot.

use roomdb::{Database, Error, Options};
use roomdb_sim::SimVfs;

#[test]
fn transactions_and_snapshots_stream_a_large_value_in_order() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", Options::default()).unwrap();
    let value: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let t = db.begin().unwrap();
    t.put(b"big", &value).unwrap();
    t.commit().unwrap();

    let snap = db.snapshot().unwrap();
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let found = snap
        .get_chunks(b"big", |chunk| {
            parts.push(chunk.to_vec());
            Ok(())
        })
        .unwrap();
    assert!(found);
    assert!(parts.len() > 1, "a 100 KB value should span several pages");
    assert_eq!(parts.concat(), value);
    assert_eq!(snap.get(b"big").unwrap(), Some(value));

    let t = db.begin().unwrap();
    let mut calls = 0;
    let err = t
        .get_chunks(b"big", |_| {
            calls += 1;
            if calls == 2 {
                Err(Error::Conflict("stop".to_string()))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m == "stop"),
        "got {err:?}"
    );
    assert_eq!(calls, 2);
    assert!(!t.get_chunks(b"absent", |_| Ok(())).unwrap());
    t.commit().unwrap();
}
