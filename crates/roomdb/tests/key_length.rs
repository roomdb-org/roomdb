//! The largest user key. A stored key carries one byte of prefix, so the limit on user keys is one
//! less than the tree's limit on stored keys, and the error reports the user key's length.

use roomdb::{Database, Error, Options};
use roomdb_sim::SimVfs;

/// The largest user key for the default page size. The tree accepts page_size / 8 stored bytes,
/// and one of them is the user-key prefix. Computed here rather than read from `max_key_len`, so
/// a change to that method cannot move the expectation with it.
fn expected_max() -> usize {
    Options::default().page_size as usize / 8 - 1
}

#[test]
fn max_key_len_is_the_largest_user_key_not_the_largest_stored_key() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", Options::default()).unwrap();
    assert_eq!(db.max_key_len(), expected_max());
}

#[test]
fn a_user_key_at_the_maximum_length_round_trips() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", Options::default()).unwrap();
    let max = expected_max();
    let key: Vec<u8> = (0..max).map(|i| (i % 251) as u8).collect();

    db.put(&key, b"at the limit").unwrap();
    assert_eq!(db.get(&key).unwrap(), Some(b"at the limit".to_vec()));

    let mut chunks = Vec::new();
    assert!(
        db.get_chunks(&key, |chunk| {
            chunks.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(chunks, b"at the limit");

    assert!(db.delete(&key).unwrap());
    assert_eq!(db.get(&key).unwrap(), None);
}

#[test]
fn one_byte_more_than_the_maximum_is_refused_with_the_key_length_error() {
    let vfs = SimVfs::new();
    let db = Database::create(&vfs, "db", Options::default()).unwrap();
    let max = expected_max();
    let too_long = vec![b'k'; max + 1];

    let err = db.put(&too_long, b"x").unwrap_err();
    assert!(
        matches!(err, Error::KeyTooLarge { len, max: reported } if len == max + 1 && reported == max),
        "got {err:?}"
    );
    assert_eq!(db.get(&too_long).unwrap(), None, "nothing was written");

    let tx = db.begin().unwrap();
    let err = tx.put(&too_long, b"x").unwrap_err();
    assert!(
        matches!(err, Error::KeyTooLarge { len, max: reported } if len == max + 1 && reported == max),
        "got {err:?}"
    );
    tx.commit().unwrap();
    assert_eq!(db.get(&too_long).unwrap(), None);
}
