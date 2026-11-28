//! Key-value writes into the SQL keyspace are refused, and the SQL data they would have reached
//! stays intact. Every test drives the database through `roomdb` alone, on a simulated file system.

use roomdb::{Database, Error, Options, Value};
use roomdb_sim::SimVfs;

/// The catalog row key of the table `accounts`: the reserved byte, the table tag, then the name.
fn accounts_catalog_key() -> Vec<u8> {
    [&[0xff, b't'][..], b"accounts"].concat()
}

/// A database with one table, `accounts`, holding two rows.
fn db_with_accounts(vfs: &SimVfs) -> Database<SimVfs> {
    let db = Database::create(vfs, "db", Options::default()).unwrap();
    db.execute(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT); \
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

#[test]
fn a_put_of_a_catalog_key_is_refused_and_leaves_the_table_unchanged() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);

    let err = db.put(&accounts_catalog_key(), b"garbage").unwrap_err();
    assert!(matches!(err, Error::ReservedKey), "got {err:?}");

    // Had the put reached the catalog row, the table would no longer decode.
    assert_eq!(account_rows(&db), before);
    db.execute("INSERT INTO accounts VALUES (3, 'cy')").unwrap();
    assert_eq!(account_rows(&db).len(), 3);
}

#[test]
fn a_put_of_any_reserved_key_is_refused() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);
    let index_key = [&[0xff, b'i'][..], b"accounts_by_name"].concat();
    let counter_key = [0xff, b'n'];
    let reserved: [&[u8]; 4] = [&[0xff], &[0xff, 0x00, 0x01], &counter_key, &index_key];

    for key in reserved {
        let err = db.put(key, b"x").unwrap_err();
        assert!(matches!(err, Error::ReservedKey), "{key:?} gave {err:?}");
    }
    assert_eq!(account_rows(&db), before);
}

#[test]
fn a_put_of_a_reserved_key_in_a_transaction_is_refused_and_the_transaction_still_commits() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);

    let tx = db.begin().unwrap();
    tx.put(b"ordinary", b"kept").unwrap();
    let err = tx.put(&accounts_catalog_key(), b"garbage").unwrap_err();
    assert!(matches!(err, Error::ReservedKey), "got {err:?}");
    tx.commit().unwrap();

    assert_eq!(db.get(b"ordinary").unwrap(), Some(b"kept".to_vec()));
    assert_eq!(account_rows(&db), before);
}

#[test]
fn a_delete_of_a_catalog_key_is_refused_and_the_table_stays_readable() {
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);
    let before = account_rows(&db);

    let err = db.delete(&accounts_catalog_key()).unwrap_err();
    assert!(matches!(err, Error::ReservedKey), "got {err:?}");

    // Had the delete reached the catalog row, the table would vanish from SQL.
    assert_eq!(account_rows(&db), before);
    let tx = db.begin().unwrap();
    let err = tx.delete(&accounts_catalog_key()).unwrap_err();
    assert!(matches!(err, Error::ReservedKey), "got {err:?}");
    tx.rollback().unwrap();
    assert_eq!(account_rows(&db), before);
}

#[test]
fn ordinary_keys_still_work_beside_the_reserved_space() {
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
fn reads_of_reserved_keys_are_not_refused() {
    // A decision record: reads cannot corrupt SQL data, so only writes are refused. If reads are
    // refused later, this test changes with that decision.
    let vfs = SimVfs::new();
    let db = db_with_accounts(&vfs);

    assert!(db.get(&accounts_catalog_key()).unwrap().is_some());
    assert_eq!(db.get(&[0xff, 0xff, 0xff]).unwrap(), None);
}
