//! Streaming reads through `Database` and `ReadOnly`. Each wraps a snapshot, so these tests check
//! the chunks a caller receives, with no lock held across the caller's code.

use std::process::Command;

use roomdb::{Database, Error, Options, OsVfs, Result};
use roomdb_testutil::TempDir;

const ROLE_VAR: &str = "ROOMDB_STREAM_ROLE";
const PATH_VAR: &str = "ROOMDB_STREAM_PATH";
/// Larger than a page quarter at the default page size, so the value is stored in an overflow chain
/// and streams in several chunks.
const LARGE: usize = 100 * 1024;

fn db_file(dir: &TempDir) -> String {
    dir.path()
        .join("stream.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Streams `key` through `get_chunks` and returns the chunks and the result.
fn collect(
    stream: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<bool>,
) -> (Vec<Vec<u8>>, Result<bool>) {
    let mut chunks = Vec::new();
    let result = stream(&mut |chunk: &[u8]| {
        chunks.push(chunk.to_vec());
        Ok(())
    });
    (chunks, result)
}

#[test]
fn database_streams_a_large_value_in_chunks() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    let value = pattern(LARGE);
    db.put(b"big", &value).unwrap();

    let (chunks, found) = collect(|visit| db.get_chunks(b"big", |c| visit(c)));
    assert!(found.unwrap());
    assert!(
        chunks.len() > 1,
        "a {LARGE}-byte value came in {} chunk(s), so it did not stream",
        chunks.len()
    );
    assert_eq!(chunks.concat(), value);
}

#[test]
fn read_only_handle_streams_a_large_value_in_chunks() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    let value = pattern(LARGE);
    db.put(b"big", &value).unwrap();
    db.checkpoint().unwrap();

    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    let (chunks, found) = collect(|visit| reader.get_chunks(b"big", |c| visit(c)));
    assert!(found.unwrap());
    assert!(chunks.len() > 1, "the read-only handle did not stream");
    assert_eq!(chunks.concat(), value);
}

#[test]
fn absent_key_passes_no_chunk_and_returns_false() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"present", &pattern(LARGE)).unwrap();
    db.checkpoint().unwrap();

    let (chunks, found) = collect(|visit| db.get_chunks(b"absent", |c| visit(c)));
    assert!(!found.unwrap());
    assert!(
        chunks.is_empty(),
        "an absent key passed {} chunk(s)",
        chunks.len()
    );

    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    let (chunks, found) = collect(|visit| reader.get_chunks(b"absent", |c| visit(c)));
    assert!(!found.unwrap());
    assert!(
        chunks.is_empty(),
        "an absent key passed {} chunk(s)",
        chunks.len()
    );
}

/// Runs `stream` with a closure that fails on its first chunk, and checks that the stream stops
/// there and returns that error.
fn stop_after_first_chunk(
    name: &str,
    stream: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<bool>,
) {
    let mut calls = 0;
    let result = stream(&mut |_chunk: &[u8]| {
        calls += 1;
        Err(Error::Conflict("stop after the first chunk".to_owned()))
    });
    assert_eq!(
        calls, 1,
        "{name}: the stream went on after the closure failed"
    );
    assert!(
        matches!(&result, Err(Error::Conflict(msg)) if msg == "stop after the first chunk"),
        "{name}: got {result:?}, expected the closure's error"
    );
}

#[test]
fn closure_error_stops_the_stream_and_is_returned() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"big", &pattern(LARGE)).unwrap();
    db.checkpoint().unwrap();

    stop_after_first_chunk("database", |visit| db.get_chunks(b"big", |c| visit(c)));
    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    stop_after_first_chunk("read-only", |visit| reader.get_chunks(b"big", |c| visit(c)));
}

/// Child: commits a large value and checkpoints, then exits. The parent reads it through a
/// read-only handle once this process has gone.
#[test]
fn child_stream_writer() {
    if std::env::var(ROLE_VAR).as_deref() != Ok("stream-writer") {
        return;
    }
    let path = std::env::var(PATH_VAR).expect("the parent sets the database path");
    let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"big", &pattern(LARGE)).unwrap();
    db.checkpoint().unwrap();
}

#[test]
fn read_only_handle_streams_a_value_committed_by_another_process() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"other", b"placeholder").unwrap();
    db.checkpoint().unwrap();
    drop(db);

    let status = Command::new(std::env::current_exe().expect("test binary path"))
        .args(["--exact", "child_stream_writer", "--test-threads=1"])
        .env(ROLE_VAR, "stream-writer")
        .env(PATH_VAR, &path)
        .status()
        .expect("start child process");
    assert!(status.success(), "child exited with {status}");

    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    let (chunks, found) = collect(|visit| reader.get_chunks(b"big", |c| visit(c)));
    assert!(found.unwrap());
    assert!(chunks.len() > 1, "the value did not stream");
    assert_eq!(chunks.concat(), pattern(LARGE));
}
