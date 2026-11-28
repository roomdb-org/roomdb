//! A database file written with the previous format version is refused on open, not misread. The
//! previous version stored user keys without the 0x01 prefix. The file is produced by the current
//! code and its version field is then set back to the old value, because the old code is gone.

use roomdb::{Database, Error, Options, OsVfs};
use tempfile::TempDir;

/// The format version before user keys were prefixed with 0x01.
const PREVIOUS_VERSION: u32 = 4;
/// The byte offset of the format version in the file header.
const VERSION_OFFSET: usize = 24;

fn db_path(dir: &TempDir) -> String {
    dir.path()
        .join("format.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

/// Creates a database with one key, then sets its format version field to `version`.
fn file_with_version(path: &str, version: u32) {
    let db = Database::create(&OsVfs, path, Options::default()).unwrap();
    db.put(b"key", b"value").unwrap();
    drop(db);
    let mut bytes = std::fs::read(path).unwrap();
    bytes[VERSION_OFFSET..VERSION_OFFSET + 4].copy_from_slice(&version.to_le_bytes());
    std::fs::write(path, &bytes).unwrap();
}

fn expected_message(version: u32) -> String {
    format!("unsupported format version {version}, expected 5")
}

#[test]
fn a_file_with_the_previous_format_version_is_refused_on_open() {
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);
    file_with_version(&path, PREVIOUS_VERSION);

    match Database::open(&OsVfs, &path, Options::default()) {
        Err(Error::Corrupt(message)) => {
            assert!(
                message.contains(&expected_message(PREVIOUS_VERSION)),
                "{message}"
            );
        }
        Err(other) => panic!("expected a format version refusal, got {other:?}"),
        Ok(_) => panic!("a file with the previous format version was opened"),
    }
}

#[test]
fn a_file_with_the_previous_format_version_is_refused_by_a_read_only_open() {
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);
    file_with_version(&path, PREVIOUS_VERSION);

    match Database::open_read_only(&OsVfs, &path, Options::default()) {
        Err(Error::Corrupt(message)) => {
            assert!(
                message.contains(&expected_message(PREVIOUS_VERSION)),
                "{message}"
            );
        }
        Err(other) => panic!("expected a format version refusal, got {other:?}"),
        Ok(_) => panic!("a file with the previous format version was opened"),
    }
}

#[test]
fn a_file_with_the_current_format_version_opens_and_reads_back() {
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"key", b"value").unwrap();
    drop(db);

    let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
    assert_eq!(db.get(b"key").unwrap(), Some(b"value".to_vec()));
}
