//! Key-value keys live in their own namespace, apart from SQL keys. A user key is stored with a
//! leading 0x01 byte, so no key-value write can reach a table row, an index entry or a catalog row.
//! Every test drives the database through `roomdb` alone, on a simulated file system.

use roomdb::{Database, Options, Value};
use roomdb_sim::SimVfs;

/// The catalog row key of the table `accounts`: the byte 0xff, the table tag, then the name.
fn accounts_catalog_key() -> Vec<u8> {
    [&[0xff, b't'][..], b"accounts"].concat()
}

/// A database with one table, `accounts` (id 1), holding two rows, and an index on `name` (id 2).
fn db_with_accounts(vfs: &SimVfs) -> Database<SimVfs> {
    let db = Database::create(vfs, "db", Options::default()).unwrap();
    db.execute(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT); \
         CREATE INDEX accounts_by_name ON accounts (name); \
         INSERT INTO accounts VALUES (1, 'ann'), (2, 'bo')",
    )
    .unwrap();
    db
}

/// The rows of `accounts`, in key order, read through SQL on the latest committed data.
fn account_rows(db: &Database<SimVfs>) -> Vec<Vec<Value>> {
    db.query("SELECT id, name FROM accounts ORDER BY id")
        .unwrap()
        .into_rows()
}

/// The rows of `accounts` in name order. The index is the access path for this query.
fn account_rows_by_name(db: &Database<SimVfs>) -> Vec<Vec<Value>> {
    db.query("SELECT id, name FROM accounts ORDER BY name")
        .unwrap()
        .into_rows()
}

#[test]
fn a_put_of_a_catalog_shaped_key_is_kept_apart_from_the_catalog() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);
    let key = accounts_catalog_key();

    db.put(&key, b"garbage").unwrap();
    assert_eq!(db.get(&key).unwrap(), Some(b"garbage".to_vec()));

    // The catalog row is untouched: the table still decodes and accepts writes.
    assert_eq!(account_rows(&db), before);
    db.execute("INSERT INTO accounts VALUES (3, 'cy')").unwrap();
    assert_eq!(account_rows(&db).len(), 3);
}

#[test]
fn a_delete_of_a_catalog_shaped_key_leaves_the_table_readable() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);

    // Nothing was stored under this key, so the delete finds nothing and the table stays.
    assert!(!db.delete(&accounts_catalog_key()).unwrap());
    assert_eq!(account_rows(&db), before);

    let tx = db.begin().unwrap();
    assert!(!tx.delete(&accounts_catalog_key()).unwrap());
    tx.rollback().unwrap();
    assert_eq!(account_rows(&db), before);
}

#[test]
fn keys_starting_with_0xff_round_trip_through_put_get_and_delete() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);
    let keys: [&[u8]; 4] = [&[0xff], &[0xff, 0x00, 0x01], &[0xff, b'n'], &[0xff, 0xff]];

    for key in keys {
        db.put(key, b"value").unwrap();
        assert_eq!(db.get(key).unwrap(), Some(b"value".to_vec()), "{key:?}");
        assert!(db.delete(key).unwrap(), "{key:?} was present");
        assert_eq!(db.get(key).unwrap(), None, "{key:?} is gone");
        assert!(!db.delete(key).unwrap(), "{key:?} was already gone");
    }
    assert_eq!(account_rows(&db), before);
}

#[test]
fn keys_starting_with_0x01_round_trip_and_stay_distinct_from_their_tails() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);
    let keys: [&[u8]; 4] = [
        &[0x01],
        &[0x01, 0x01],
        &[0x01, 0xff],
        &[0x01, 0x00, 0x00, 0x01],
    ];

    for key in keys {
        db.put(key, b"value").unwrap();
        assert_eq!(db.get(key).unwrap(), Some(b"value".to_vec()), "{key:?}");
    }

    // A user key and the same key with a 0x01 in front are different keys.
    db.put(b"a", b"plain").unwrap();
    db.put(&[0x01, b'a'], b"prefixed").unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"plain".to_vec()));
    assert_eq!(db.get(&[0x01, b'a']).unwrap(), Some(b"prefixed".to_vec()));
    db.put(b"", b"empty").unwrap();
    assert_eq!(db.get(&[0x01]).unwrap(), Some(b"value".to_vec()));
    assert_eq!(db.get(b"").unwrap(), Some(b"empty".to_vec()));
    assert!(db.delete(b"a").unwrap());
    assert!(db.delete(&[0x01, b'a']).unwrap());
    assert!(db.delete(b"").unwrap());

    for key in keys {
        assert!(db.delete(key).unwrap(), "{key:?} was present");
        assert_eq!(db.get(key).unwrap(), None, "{key:?} is gone");
    }
    assert_eq!(account_rows(&db), before);
}

#[test]
fn a_key_shaped_like_a_table_or_index_id_does_not_reach_its_rows() {
    // Table `accounts` has id 1 and its index has id 2. Their keys begin with 00 00 00 01 and
    // 00 00 00 02, so the stored form of a user key is what keeps them apart.
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let rows = account_rows(&db);
    let rows_by_name = account_rows_by_name(&db);
    let table_id_key = [0x00, 0x00, 0x00, 0x01];
    let index_id_key = [0x00, 0x00, 0x00, 0x02];

    db.put(&table_id_key, b"kv").unwrap();
    db.put(&[0x00, 0x00, 0x00, 0x01, 0xff], b"kv tail").unwrap();
    db.put(&index_id_key, b"kv index").unwrap();

    assert_eq!(db.get(&table_id_key).unwrap(), Some(b"kv".to_vec()));
    assert_eq!(db.get(&index_id_key).unwrap(), Some(b"kv index".to_vec()));
    assert_eq!(account_rows(&db), rows, "the table scan sees the same rows");
    assert_eq!(
        account_rows_by_name(&db),
        rows_by_name,
        "the index scan sees the same rows"
    );

    // SQL still writes to the table after the key-value writes.
    db.execute("INSERT INTO accounts VALUES (3, 'cy')").unwrap();
    assert_eq!(account_rows(&db).len(), 3);
}

#[test]
fn ordinary_keys_still_work_beside_the_sql_space() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);

    db.put(b"plain", b"1").unwrap();
    db.put(&[0xfe, 0xff], b"2").unwrap();
    db.put(&[0x00], b"3").unwrap();
    assert_eq!(db.get(b"plain").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(&[0xfe, 0xff]).unwrap(), Some(b"2".to_vec()));
    assert_eq!(db.get(&[0x00]).unwrap(), Some(b"3".to_vec()));
    assert!(db.delete(b"plain").unwrap());
    assert_eq!(db.get(b"plain").unwrap(), None);

    assert_eq!(account_rows(&db).len(), 2);
}

#[test]
fn a_key_value_read_of_a_catalog_key_does_not_see_the_catalog_row() {
    // Reads go through the same mapping as writes, so the catalog row is never returned.
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);

    assert_eq!(db.get(&accounts_catalog_key()).unwrap(), None);
    assert_eq!(db.get(&[0xff, 0xff, 0xff]).unwrap(), None);
    let mut seen = Vec::new();
    let found = db
        .get_chunks(&accounts_catalog_key(), |chunk| {
            seen.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert!(!found);
    assert!(seen.is_empty());
}

#[test]
fn a_transaction_sees_its_own_key_value_writes_under_the_mapping() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);

    let tx = db.begin().unwrap();
    tx.put(&[0xff], b"inside").unwrap();
    let mut seen = Vec::new();
    assert!(
        tx.get_chunks(&[0xff], |chunk| {
            seen.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(seen, b"inside");
    assert_eq!(tx.get(&[0xff]).unwrap(), Some(b"inside".to_vec()));
    tx.commit().unwrap();
    assert_eq!(db.get(&[0xff]).unwrap(), Some(b"inside".to_vec()));
}
