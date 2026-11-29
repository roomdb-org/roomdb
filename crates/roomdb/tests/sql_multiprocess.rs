//! Multi-process SQL test on real files. A writer process runs SQL through `OsVfs`, and a
//! read-only handle in the test process runs SELECT on the same file.
//!
//! The writer is this test binary run again with `--exact` on `child_sql_writer`, as in
//! `multiprocess.rs`. Its role, path and batch count come in environment variables, and the child
//! does nothing unless its role is set.
//!
//! Every wait has a deadline. The parent waits for the markers the child prints, at most
//! `WAIT_DEADLINE` each, and its read loop is capped by `LOOP_DEADLINE`, so a hung child fails the
//! test instead of hanging it. Nothing sleeps. The child's output is read on a thread, because a
//! blocking read cannot honour a deadline.
//!
//! The assertions hold under every interleaving. How many reads overlapped the writer depends on
//! scheduling, so the test reports that count and does not assert it.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use roomdb::{Database, Options, OsVfs, SystemClock, Value};
use roomdb_common::Clock;
use roomdb_testutil::TempDir;

const ROLE_VAR: &str = "ROOMDB_SQL_MP_ROLE";
const PATH_VAR: &str = "ROOMDB_SQL_MP_PATH";
const COUNT_VAR: &str = "ROOMDB_SQL_MP_COUNT";

/// RoomDB v1 refuses a table without a primary key, so the key is `(batch, seq)`.
const SCHEMA: &str =
    "CREATE TABLE t (batch INTEGER, seq INTEGER, checksum INTEGER, PRIMARY KEY (batch, seq))";
const QUERY: &str = "SELECT batch, seq, checksum FROM t ORDER BY batch, seq";
const ROWS_PER_BATCH: usize = 4;
/// Batches the writer commits before it opens its last transaction.
const BATCHES: u32 = 40;
/// The writer checkpoints after this many committed batches.
const CHECKPOINT_EVERY: u32 = 8;
/// Longest the parent waits for one marker line from the child.
const WAIT_DEADLINE: Duration = Duration::from_secs(60);
/// Longest the parent's read loop runs before the writer opens its last transaction.
const LOOP_DEADLINE: Duration = Duration::from_secs(120);

fn role_is(role: &str) -> bool {
    std::env::var(ROLE_VAR).is_ok_and(|value| value == role)
}

fn child_path() -> String {
    std::env::var(PATH_VAR).expect("ROOMDB_SQL_MP_PATH is set for children")
}

fn child_count() -> u32 {
    std::env::var(COUNT_VAR)
        .expect("ROOMDB_SQL_MP_COUNT is set for children")
        .parse()
        .expect("ROOMDB_SQL_MP_COUNT is a number")
}

fn db_file(dir: &TempDir) -> String {
    dir.path()
        .join("sql_mp.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

/// The checksum stored with row `seq` of batch `batch`.
fn checksum(batch: i64, seq: i64) -> i64 {
    batch * 1000 + seq
}

/// One transaction's INSERT: `ROWS_PER_BATCH` rows, all with batch number `batch`.
fn insert_batch(batch: i64) -> String {
    let values: Vec<String> = (0..ROWS_PER_BATCH)
        .map(|seq| {
            let seq = seq as i64;
            format!("({batch}, {seq}, {})", checksum(batch, seq))
        })
        .collect();
    format!("INSERT INTO t VALUES {}", values.join(", "))
}

fn int(value: &Value) -> i64 {
    value
        .as_integer()
        .unwrap_or_else(|| panic!("expected an integer, got {value:?}"))
}

/// Checks the rows of one query and returns how many there are. Each batch must hold all
/// `ROWS_PER_BATCH` rows, with sequence numbers 0 up to that count and the right checksums. The
/// batches must run 1, 2, 3 with no gap, since the writer commits them in order.
fn check_rows(rows: &[Vec<Value>]) -> usize {
    let mut batches: BTreeMap<i64, Vec<(i64, i64)>> = BTreeMap::new();
    for row in rows {
        let [batch, seq, sum] = row.as_slice() else {
            panic!("a row has {} columns, expected 3", row.len());
        };
        let (batch, seq, sum) = (int(batch), int(seq), int(sum));
        batches.entry(batch).or_default().push((seq, sum));
    }
    for (index, (batch, entries)) in batches.iter().enumerate() {
        assert_eq!(*batch, index as i64 + 1, "batches are not consecutive");
        assert_eq!(
            entries.len(),
            ROWS_PER_BATCH,
            "batch {batch} is partial: {entries:?}"
        );
        for (i, (seq, sum)) in entries.iter().enumerate() {
            assert_eq!(*seq, i as i64, "batch {batch} has a wrong sequence number");
            assert_eq!(
                *sum,
                checksum(*batch, *seq),
                "batch {batch} row {seq} has a wrong checksum"
            );
        }
    }
    rows.len()
}

/// A child process running one `child_*` function of this binary. Its output is read on a
/// thread and handed over through a channel, so the parent can wait with a deadline.
struct ChildProcess {
    process: std::process::Child,
    lines: Receiver<String>,
    stdin: ChildStdin,
}

impl ChildProcess {
    fn start(test: &str, role: &str, path: &str, count: u32) -> Self {
        let mut process = Command::new(std::env::current_exe().expect("test binary path"))
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(ROLE_VAR, role)
            .env(PATH_VAR, path)
            .env(COUNT_VAR, count.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start child process");
        let stdout: ChildStdout = process.stdout.take().expect("child stdout is piped");
        let stdin: ChildStdin = process.stdin.take().expect("child stdin is piped");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            process,
            lines,
            stdin,
        }
    }

    /// Waits until a line containing `marker` arrives, for at most `WAIT_DEADLINE`. A child that
    /// exits first fails the wait at once.
    fn await_marker(&mut self, marker: &str) {
        let mut seen = Vec::new();
        loop {
            match self.lines.recv_timeout(WAIT_DEADLINE) {
                Ok(line) if line.contains(marker) => return,
                Ok(line) => seen.push(line),
                Err(RecvTimeoutError::Timeout) => panic!(
                    "no {marker} within {WAIT_DEADLINE:?}; the child printed:\n{}",
                    seen.join("\n")
                ),
                Err(RecvTimeoutError::Disconnected) => panic!(
                    "the child exited before {marker}; it printed:\n{}",
                    seen.join("\n")
                ),
            }
        }
    }

    /// Returns whether a line containing `marker` has arrived. It does not wait.
    fn has_marker(&mut self, marker: &str) -> bool {
        loop {
            match self.lines.try_recv() {
                Ok(line) if line.contains(marker) => return true,
                Ok(_) => {}
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return false,
            }
        }
    }

    /// Whether the child is still running.
    fn is_running(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    /// Writes one line to the child's standard input.
    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}")
            .and_then(|()| self.stdin.flush())
            .expect("send a line to the child");
    }

    /// Waits for the child to finish, and asserts that it succeeded.
    fn finish(mut self) {
        let status = self.process.wait().expect("wait for child");
        assert!(status.success(), "child exited with {status}");
    }
}

impl Drop for ChildProcess {
    /// A failed assertion in the parent must not leave the writer holding the write lease.
    fn drop(&mut self) {
        // The child may already have exited, which is not an error here.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn reader_in_another_process_sees_only_whole_committed_batches() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    // The file must exist before the child opens it. The child creates the table.
    drop(Database::create(&OsVfs, &path, Options::default()).unwrap());
    let mut writer = ChildProcess::start("child_sql_writer", "sql-writer", &path, BATCHES);
    writer.await_marker("READY");
    let reader = Database::open_read_only(&OsVfs, &path, Options::default())
        .expect("a reader opens beside a writer");

    // The loop runs while the writer commits its batches. It ends when the writer opens its last
    // transaction. `LOOP_DEADLINE` only stops a hung writer.
    let clock = SystemClock::new();
    let started = clock.now_nanos();
    let deadline = LOOP_DEADLINE.as_nanos() as u64;
    let (mut reads, mut conflicts, mut last_rows) = (0u32, 0u32, 0usize);
    while !writer.has_marker("OPEN") {
        assert!(
            writer.is_running(),
            "the writer exited before it opened its last transaction"
        );
        assert!(
            clock.now_nanos() - started <= deadline,
            "the writer did not open its last transaction within {LOOP_DEADLINE:?}"
        );
        match reader.query(QUERY) {
            Ok(set) => {
                let rows = check_rows(set.rows());
                assert!(
                    rows >= last_rows,
                    "the row count fell from {last_rows} to {rows}"
                );
                last_rows = rows;
                reads += 1;
            }
            Err(e) if e.is_conflict() => conflicts += 1,
            Err(e) => panic!("the reader failed with an unexpected error: {e}"),
        }
    }

    // The writer's last transaction is open now, and it stays open until the parent sends a
    // line. A snapshot cannot start while it is open, so each query must conflict.
    for _ in 0..3 {
        match reader.query(QUERY) {
            Ok(_) => panic!("a reader saw data while a writer transaction was open"),
            Err(e) => assert!(
                e.is_conflict(),
                "expected a conflict while the writer's transaction is open, got: {e}"
            ),
        }
    }

    writer.send("commit");
    writer.await_marker("DONE");
    let set = reader
        .query(QUERY)
        .expect("a reader succeeds once the writer's transaction has committed");
    let rows = check_rows(set.rows());
    assert_eq!(
        rows,
        (BATCHES as usize + 1) * ROWS_PER_BATCH,
        "not every committed batch is visible"
    );
    writer.finish();

    eprintln!(
        "sql: {reads} reads succeeded and {conflicts} conflicted while the writer ran, \
         ended by writer-open after {} ms; {rows} rows after commit",
        (clock.now_nanos() - started) / 1_000_000
    );
}

/// Child: the SQL writer. It creates the table and reports `READY`. Then it commits batches of
/// `ROWS_PER_BATCH` rows, one transaction each. Its last batch is left uncommitted, and it reports
/// `OPEN`, until the parent sends a line. Then it commits that batch and reports `DONE`.
#[test]
fn child_sql_writer() {
    if !role_is("sql-writer") {
        return;
    }
    let db = Database::open(&OsVfs, &child_path(), Options::default()).unwrap();
    db.execute(SCHEMA).unwrap();
    println!("READY");
    let committed = i64::from(child_count());
    for batch in 1..=committed {
        let tx = db.begin().unwrap();
        tx.execute(&insert_batch(batch)).unwrap();
        tx.commit().unwrap();
        if batch % i64::from(CHECKPOINT_EVERY) == 0 {
            db.checkpoint().unwrap();
        }
    }
    let tx = db.begin().unwrap();
    tx.execute(&insert_batch(committed + 1)).unwrap();
    println!("OPEN");
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .expect("read the parent's signal");
    tx.commit().unwrap();
    println!("DONE");
}
