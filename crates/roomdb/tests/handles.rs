//! Open files per handle. A handle keeps its own slot file, and opens another only to probe it, so
//! a reader holds a few files, not one per coordination slot.

use roomdb::{Database, Options, OsVfs};
use roomdb_testutil::TempDir;

/// The number of files this process has open. Both macOS and Linux list them under `/dev/fd`.
/// Windows has no such listing, so the file-count test runs on Unix only.
#[cfg(unix)]
fn open_files() -> usize {
    std::fs::read_dir("/dev/fd")
        .expect("the open files are listed")
        .count()
}

fn db_path(dir: &TempDir) -> String {
    dir.path()
        .join("handles.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

#[cfg(unix)]
#[test]
fn a_reader_holds_a_few_files_not_one_per_slot() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_path(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"key", b"value").unwrap();
    drop(db);

    let before = open_files();
    let readers: Vec<_> = (0..20)
        .map(|_| Database::open_read_only(&OsVfs, &path, Options::default()).unwrap())
        .collect();
    let per_reader = (open_files() - before) / readers.len();
    assert!(
        per_reader <= 10,
        "a reader holds {per_reader} files, expected a handful (its data, log, control and slot files)"
    );
    drop(readers);
}

#[test]
fn several_hundred_handles_open_and_close_in_sequence() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_path(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"key", b"value").unwrap();
    drop(db);

    for _ in 0..300 {
        let reader = Database::open_read_only(&OsVfs, &path, Options::default())
            .expect("a reader opens while the others are closed");
        assert_eq!(
            reader.snapshot().unwrap().get(b"key").unwrap(),
            Some(b"value".to_vec())
        );
    }
}
