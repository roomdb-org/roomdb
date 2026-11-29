//! A `get_chunks` closure that calls back into the same database.
//!
//! `get_chunks` runs its closure while the facade holds the database lock, so a closure that calls
//! into the same database waits on a lock its own thread holds, and the call never returns. The
//! documentation says so. This file checks it.
//!
//! The re-entrant call runs in child processes, so a hang ends only the child. The mechanism
//! follows `multiprocess.rs`: a child is this test binary run again with `--exact` on
//! `child_reentry`, and its role is passed in an environment variable. Each child gets its own
//! database file, because a child that hangs holds the write lease.
//!
//! The parent waits with a deadline, polling `try_wait` against the facade's `SystemClock`, the
//! same way `multiprocess.rs` does. It does not sleep. A plain child, whose closure does not call
//! back, must exit with success before the deadline. A re-entrant child must still be running at
//! the deadline, and the parent then kills it. A re-entrant child writes a marker just before its
//! call, so the parent can tell that it reached the call and never returned from it.

use std::fs;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

use roomdb::{Database, Options, OsVfs, SystemClock};
use roomdb_common::Clock;
use roomdb_testutil::TempDir;

const ROLE_VAR: &str = "ROOMDB_REENTRY_ROLE";
const PATH_VAR: &str = "ROOMDB_REENTRY_PATH";

/// The key each child streams. Its value spans several chunks, so the closure runs more than once
/// in the plain children.
const KEY: &[u8] = b"big";
const VALUE_LEN: u32 = 100_000;
/// The facade types whose `get_chunks` is tested. Each one holds the database lock while it calls
/// the closure.
const KINDS: [&str; 4] = ["database", "snapshot", "transaction", "readonly"];
/// How long the parent waits for the children. A plain child finishes in well under a second. A
/// re-entrant child is still running when this passes, which is the hang the documentation
/// describes. Every run of the test waits this long, because the re-entrant children never end.
const TIMEOUT: Duration = Duration::from_secs(10);

fn db_file(dir: &TempDir) -> String {
    dir.path()
        .join("reentry.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

fn outcome_path(path: &str) -> String {
    format!("{path}-outcome")
}

/// Written by a re-entrant child just before its call to `get`, so the parent knows the child
/// reached the call.
fn entered_path(path: &str) -> String {
    format!("{path}-entered")
}

/// Creates the database a child will open, with `KEY` committed and checkpointed.
fn seed(path: &str) {
    let db = Database::create(&OsVfs, path, Options::default()).unwrap();
    let value: Vec<u8> = (0..VALUE_LEN).map(|i| (i % 251) as u8).collect();
    db.put(KEY, &value).unwrap();
    db.checkpoint().unwrap();
}

/// Formats what a child saw: the outer `get_chunks` result, and what the re-entrant `get` returned,
/// if the closure made that call.
fn describe(found: roomdb::Result<bool>, reentered: Option<roomdb::Result<bool>>) -> String {
    format!("found={found:?} reentered={reentered:?}")
}

/// A child process running `child_reentry` for one role, `kind:mode`.
struct Worker {
    process: Child,
    role: String,
    path: String,
}

impl Worker {
    fn start(role: &str, path: &str) -> Self {
        let process = Command::new(std::env::current_exe().expect("test binary path"))
            .args([
                "--exact",
                "child_reentry",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE_VAR, role)
            .env(PATH_VAR, path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start child process");
        Self {
            process,
            role: role.to_owned(),
            path: path.to_owned(),
        }
    }

    /// Whether the child is still running.
    fn is_running(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    /// The child's exit status, or `None` while it runs.
    fn exit_status(&mut self) -> Option<ExitStatus> {
        self.process.try_wait().expect("poll child")
    }

    /// What the child wrote before it returned, if it returned.
    fn outcome(&self) -> Option<String> {
        fs::read_to_string(outcome_path(&self.path)).ok()
    }

    /// Whether the child reached the re-entrant call.
    fn entered(&self) -> bool {
        fs::metadata(entered_path(&self.path)).is_ok()
    }

    /// Ends the child as a power cut would: no drop code, no unlock beyond what the kernel does.
    fn kill(&mut self) {
        // The child may already have exited, which is not an error here.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Worker {
    /// A failed assertion in the parent must not leave a hung child behind.
    fn drop(&mut self) {
        self.kill();
    }
}

/// Child: streams `KEY` through one facade type. In `reenter` mode the closure calls `get` on the
/// same database, and the child records what that call returned. Without a role it does nothing,
/// so an ordinary test run passes it at once.
#[test]
fn child_reentry() {
    let Ok(role) = std::env::var(ROLE_VAR) else {
        return;
    };
    let (kind, mode) = role.split_once(':').expect("role is kind:mode");
    let path = std::env::var(PATH_VAR).expect("ROOMDB_REENTRY_PATH is set for children");
    let reenter = mode == "reenter";

    let outcome = match kind {
        "database" => {
            let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
            let mut reentered = None;
            let found = db.get_chunks(KEY, |_| {
                if reenter {
                    fs::write(entered_path(&path), "").expect("write marker");
                    reentered = Some(db.get(KEY).map(|v| v.is_some()));
                }
                Ok(())
            });
            describe(found, reentered)
        }
        "snapshot" => {
            let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
            let snapshot = db.snapshot().unwrap();
            let mut reentered = None;
            let found = snapshot.get_chunks(KEY, |_| {
                if reenter {
                    fs::write(entered_path(&path), "").expect("write marker");
                    reentered = Some(db.get(KEY).map(|v| v.is_some()));
                }
                Ok(())
            });
            describe(found, reentered)
        }
        "transaction" => {
            let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
            let tx = db.begin().unwrap();
            let mut reentered = None;
            let found = tx.get_chunks(KEY, |_| {
                if reenter {
                    fs::write(entered_path(&path), "").expect("write marker");
                    reentered = Some(db.get(KEY).map(|v| v.is_some()));
                }
                Ok(())
            });
            describe(found, reentered)
        }
        "readonly" => {
            let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
            let mut reentered = None;
            let found = reader.get_chunks(KEY, |_| {
                if reenter {
                    fs::write(entered_path(&path), "").expect("write marker");
                    reentered = Some(reader.get(KEY).map(|v| v.is_some()));
                }
                Ok(())
            });
            describe(found, reentered)
        }
        other => panic!("unknown kind {other}"),
    };
    fs::write(outcome_path(&path), outcome).expect("write child outcome");
}

/// Every facade type's `get_chunks` is started twice: once with a closure that does not call back,
/// and once with a closure that calls `get` on the same database. The plain children must finish
/// before the timeout, with the value streamed. The re-entrant children must still be running when
/// the timeout passes, after they wrote their marker, so the re-entrant call blocks. The parent
/// then kills them.
#[test]
fn get_chunks_closure_that_calls_back_into_its_database_blocks_and_a_plain_one_completes() {
    let clock = SystemClock::new();
    let started = clock.now_nanos();
    let deadline = TIMEOUT.as_nanos() as u64;
    let mut runs: Vec<(Worker, TempDir)> = Vec::new();
    // When each child was started, so a finish time can be measured from its own start.
    let mut spawned_at: Vec<u64> = Vec::new();
    for kind in KINDS {
        for mode in ["plain", "reenter"] {
            let dir = TempDir::new().expect("temporary directory");
            let path = db_file(&dir);
            seed(&path);
            let worker = Worker::start(&format!("{kind}:{mode}"), &path);
            spawned_at.push(clock.now_nanos());
            runs.push((worker, dir));
        }
    }

    // Poll until the deadline, or until every child has exited, which happens only if no
    // re-entrant call blocks. Each child's finish time, from its own start, is recorded as it is
    // first seen to have exited.
    let mut finished_ms: Vec<Option<u64>> = vec![None; runs.len()];
    loop {
        let now = clock.now_nanos();
        let mut any_running = false;
        for (i, (worker, _)) in runs.iter_mut().enumerate() {
            if finished_ms[i].is_none() {
                if worker.is_running() {
                    any_running = true;
                } else {
                    finished_ms[i] = Some((clock.now_nanos() - spawned_at[i]) / 1_000_000);
                }
            }
        }
        if !any_running || now - started >= deadline {
            break;
        }
        std::thread::yield_now();
    }
    let elapsed_ms = (clock.now_nanos() - started) / 1_000_000;

    let mut hung = Vec::new();
    let mut slowest_plain_ms = 0;
    for (i, (worker, _dir)) in runs.iter_mut().enumerate() {
        let role = worker.role.clone();
        if role.ends_with(":plain") {
            let status = worker.exit_status().unwrap_or_else(|| {
                panic!("{role}: a closure that does not re-enter did not finish within {TIMEOUT:?}")
            });
            assert!(status.success(), "{role}: child exited with {status}");
            assert_eq!(
                worker.outcome().as_deref(),
                Some("found=Ok(true) reentered=None"),
                "{role}: the plain child did not stream the value"
            );
            let done = finished_ms[i].expect("an exited child has a finish time");
            slowest_plain_ms = slowest_plain_ms.max(done);
        } else {
            match worker.exit_status() {
                None => {
                    assert!(
                        worker.entered(),
                        "{role}: still running, but it never reached the re-entrant call"
                    );
                    hung.push(role.clone());
                    worker.kill();
                    assert_eq!(
                        worker.outcome(),
                        None,
                        "{role}: a hung child wrote an outcome"
                    );
                }
                Some(status) => {
                    let outcome = worker.outcome();
                    match outcome {
                        Some(text) => panic!(
                            "{role}: the re-entrant call returned instead of blocking; \
                             child exited with {status}, outcome {text:?}"
                        ),
                        None => panic!(
                            "{role}: the child exited with {status} inside the re-entrant \
                             call, without returning: a panic, not a block"
                        ),
                    }
                }
            }
        }
    }
    eprintln!(
        "reentry: {} plain children finished by {slowest_plain_ms} ms; {} re-entrant children \
         still blocked after {elapsed_ms} ms of a {} ms timeout: {hung:?}",
        KINDS.len(),
        hung.len(),
        TIMEOUT.as_millis()
    );
    assert_eq!(hung.len(), KINDS.len(), "every re-entrant call must block");
}
