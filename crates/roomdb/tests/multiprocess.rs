//! Multi-process tests. Each scenario runs real operating-system processes against real files
//! through `OsVfs`.
//!
//! A child process is this test binary run again with `--exact` on one `child_*` function. The
//! role is passed in an environment variable, and a `child_*` function does nothing unless its
//! role is set, so an ordinary test run passes it at once.
//!
//! Scheduling belongs to the operating system, so these tests cannot replay. They assert what
//! must hold under every interleaving, and they count how much of the run overlapped.

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};

use std::time::Duration;

use roomdb::{Database, Error, Options, OsVfs, ReadOnly, Snapshot, SystemClock, Vfs};
use roomdb_common::Clock;
use roomdb_testutil::TempDir;

mod slow_vfs;
use slow_vfs::Slow;

const ROLE_VAR: &str = "ROOMDB_MP_ROLE";
const PATH_VAR: &str = "ROOMDB_MP_PATH";
const COUNT_VAR: &str = "ROOMDB_MP_COUNT";

const ACCOUNTS: u32 = 8;
const OPENING: u64 = 1_000;
/// Transfers the bank writer makes. Each one is a commit, and macOS flushes every commit fully.
const TRANSFERS: u32 = 200;
/// The writer checkpoints this often, so readers get windows with no write transaction open.
const CHECKPOINT_EVERY: u32 = 10;
/// Snapshot attempts the sequence reader makes before it gives up on a writer that is still running.
/// It is a guard against a hung writer. The sequence writer finishes in every run, and its reader
/// makes about 300,000 attempts in the full binary, well under this cap.
const MAX_SNAPSHOT_ATTEMPTS: u32 = 10_000_000;
/// Wall-clock limit on the bank reader's loop, a guard against a hung bank writer. It is not a
/// budget: the loop ends when the writer exits, and the bank writer takes a few seconds.
const BANK_DEADLINE: Duration = Duration::from_secs(120);
const LOSER_KEYS: u32 = 50;
const KEYS: u32 = 20;
/// Rounds the sequence writer runs. Each round holds two transactions open at once.
const SEQ_ROUNDS: u32 = 150;
/// The sequence writer checkpoints after this many rounds.
const SEQ_CHECKPOINT_EVERY: u32 = 4;
/// Commits the expiry writer makes. Each one writes a log key, so a snapshot's log keys show how
/// many commits it includes.
const EXPIRY_TRANSFERS: u32 = 400;
/// Maximum transaction and snapshot age the expiry test creates its database with, in
/// milliseconds. Short enough that a snapshot expires within the writer's run, and long enough
/// that a commit with its fsync normally finishes inside it.
const EXPIRY_AGE_MS: u64 = 100;

fn role_is(role: &str) -> bool {
    std::env::var(ROLE_VAR).is_ok_and(|value| value == role)
}

fn child_path() -> String {
    std::env::var(PATH_VAR).expect("ROOMDB_MP_PATH is set for children")
}

fn child_count() -> u32 {
    std::env::var(COUNT_VAR)
        .expect("ROOMDB_MP_COUNT is set for children")
        .parse()
        .expect("ROOMDB_MP_COUNT is a number")
}

fn db_file(dir: &TempDir) -> String {
    dir.path()
        .join("mp.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

fn account(i: u32) -> Vec<u8> {
    format!("acct{i:03}").into_bytes()
}

fn balance_bytes(amount: u64) -> Vec<u8> {
    amount.to_be_bytes().to_vec()
}

fn balance_of(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("balance is eight bytes"))
}

/// A child process running one `child_*` function of this binary.
struct Worker {
    process: Child,
    stdout: BufReader<ChildStdout>,
}

impl Worker {
    fn start(test: &str, role: &str, path: &str, count: u32) -> Self {
        let mut process = Command::new(std::env::current_exe().expect("test binary path"))
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(ROLE_VAR, role)
            .env(PATH_VAR, path)
            .env(COUNT_VAR, count.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start child process");
        let stdout = BufReader::new(process.stdout.take().expect("child stdout is piped"));
        Self { process, stdout }
    }

    /// Blocks until the child prints `READY`, which it does once it holds what the test needs.
    fn await_ready(&mut self) {
        let mut seen = String::new();
        for line in (&mut self.stdout).lines() {
            let line = line.expect("read child output");
            // libtest prints the test name first, so READY may share a line with it.
            if line.contains("READY") {
                return;
            }
            seen.push_str(&line);
            seen.push('\n');
        }
        panic!("child exited before printing READY; its output was:\n{seen}");
    }

    /// Whether the child is still running.
    fn is_running(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    /// Waits for the child to finish, and asserts that it succeeded.
    fn finish(mut self) {
        let status = self.process.wait().expect("wait for child");
        assert!(status.success(), "child exited with {status}");
    }

    /// Kills the child as a power cut would end it: no drop code, no commit, no unlock.
    fn kill(&mut self) {
        // The child may already have exited, which is not an error here.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Worker {
    /// A failed assertion in the parent must not leave a parked child holding the write lease.
    fn drop(&mut self) {
        self.kill();
    }
}

/// Parks the current thread forever, so the child holds its state until its parent kills it.
fn park_until_killed() -> ! {
    loop {
        std::thread::park();
    }
}

/// Sums every account in one snapshot. `Conflict` means a writer holds a transaction open.
fn snapshot_total(reader: &ReadOnly<OsVfs>) -> Result<u64, Error> {
    let snapshot = reader.snapshot()?;
    let mut total = 0;
    for i in 0..ACCOUNTS {
        let value = snapshot
            .get(&account(i))?
            .unwrap_or_else(|| panic!("account {i} is missing from a snapshot"));
        total += balance_of(&value);
    }
    Ok(total)
}

#[test]
fn bank_invariant_holds_for_every_snapshot_while_another_process_transfers() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    for i in 0..ACCOUNTS {
        db.put(&account(i), &balance_bytes(OPENING)).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);
    let total = OPENING * u64::from(ACCOUNTS);

    let mut writer = Worker::start("child_bank_writer", "bank-writer", &path, TRANSFERS);
    writer.await_ready();
    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();

    // The loop runs until the writer exits. `BANK_DEADLINE` only stops a hung writer, and it is
    // checked with the facade's `SystemClock`, the same clock the expiry test reads.
    let clock = SystemClock::new();
    let started = clock.now_nanos();
    let deadline_nanos = BANK_DEADLINE.as_nanos() as u64;
    let (mut taken, mut overlapped, mut conflicts) = (0u32, 0u32, 0u32);
    let ended_by_deadline = loop {
        let running = writer.is_running();
        match snapshot_total(&reader) {
            Ok(sum) => {
                assert_eq!(sum, total, "a snapshot saw a partial transfer");
                taken += 1;
                if running {
                    overlapped += 1;
                }
            }
            Err(Error::Conflict(_)) => conflicts += 1,
            Err(e) => panic!("a snapshot failed with an unexpected error: {e:?}"),
        }
        if !running {
            break false;
        }
        if clock.now_nanos() - started > deadline_nanos {
            break true;
        }
    };
    let elapsed_ms = (clock.now_nanos() - started) / 1_000_000;
    let reason = if ended_by_deadline {
        "deadline"
    } else {
        "writer-exit"
    };
    eprintln!(
        "bank: {taken} snapshots taken, {overlapped} while the writer ran, {conflicts} retries, \
         ended by {reason} after {elapsed_ms} ms"
    );
    // Panicking here drops `writer`, which kills the hung child. `finish` would block on it.
    assert!(
        !ended_by_deadline,
        "the bank writer was still running after {BANK_DEADLINE:?}"
    );
    writer.finish();

    assert!(taken > 0, "no snapshot succeeded");
    let last = snapshot_total(&reader).expect("snapshot after the writer exits");
    assert_eq!(last, total);
}

/// Keys the expiry writer commits in each transfer: one log key per commit, holding its index.
fn log_key(i: u32) -> Vec<u8> {
    format!("log{i:05}").into_bytes()
}

/// Every key the expiry test reads, accounts first, then the log keys in commit order.
fn expiry_keys() -> Vec<Vec<u8>> {
    (0..ACCOUNTS)
        .map(account)
        .chain((0..EXPIRY_TRANSFERS).map(log_key))
        .collect()
}

/// Reads every key of `keys` in one snapshot. A missing key is `None`.
fn read_all(snapshot: &Snapshot<OsVfs>, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    keys.iter().map(|key| snapshot.get(key)).collect()
}

/// Checks what one snapshot shows and returns how many commits it includes. The balances must sum
/// to the constant total. The log keys must be a prefix: log `i` is present only if every earlier
/// log is, and it holds `i`.
fn visible_commits(values: &[Option<Vec<u8>>], total: u64) -> u64 {
    let (accounts, logs) = values.split_at(ACCOUNTS as usize);
    let sum: u64 = accounts
        .iter()
        .map(|value| balance_of(value.as_ref().expect("account is in every snapshot")))
        .sum();
    assert_eq!(sum, total, "a snapshot saw a partial transfer");
    let mut visible = 0usize;
    for (i, value) in logs.iter().enumerate() {
        if let Some(bytes) = value {
            assert_eq!(
                visible, i,
                "a snapshot shows log {i} but not log {visible}, which came first"
            );
            assert_eq!(balance_of(bytes), i as u64, "log {i} holds the wrong value");
            visible += 1;
        }
    }
    visible as u64
}

/// A reader holds one snapshot at a time while another process commits and checkpoints. Every
/// snapshot read must return the values that snapshot shows, or fail with `SnapshotTooOld` once the
/// writer expires it. A re-read of one snapshot must match its first read, and an expired snapshot
/// must stay expired. The writer checkpoints after every commit, so each held snapshot is expired
/// soon after it passes the age limit, and the reader's reads race that expiry and the checkpoint
/// that follows it.
#[test]
fn snapshot_reads_during_writer_expiry_are_whole_or_too_old_in_another_process() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let age = Duration::from_millis(EXPIRY_AGE_MS);
    let db = Database::create(
        &OsVfs,
        &path,
        Options {
            max_transaction_age: age,
            ..Options::default()
        },
    )
    .unwrap();
    for i in 0..ACCOUNTS {
        db.put(&account(i), &balance_bytes(OPENING)).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);
    let total = OPENING * u64::from(ACCOUNTS);
    let keys = expiry_keys();

    let mut writer = Worker::start(
        "child_expiry_writer",
        "expiry-writer",
        &path,
        EXPIRY_TRANSFERS,
    );
    writer.await_ready();
    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    let clock = SystemClock::new();
    // A snapshot is held for at most this long, so the test ends even if no expiry comes.
    let hold_limit = 4 * age.as_nanos() as u64;

    let (mut snapshots, mut conflicts, mut reads, mut overlapped) = (0u32, 0u32, 0u32, 0u32);
    let (mut expired_snapshots, mut expired_reads) = (0u32, 0u32);
    let mut newest = 0u64;
    loop {
        // Read the writer's state before the snapshot, so the last cycle runs after it exits.
        let running_at_start = writer.is_running();
        let snapshot = match reader.snapshot() {
            Ok(snapshot) => snapshot,
            // A reader can expire under load, so SnapshotTooOld is a refused snapshot too.
            Err(Error::Conflict(_) | Error::SnapshotTooOld) => {
                conflicts += 1;
                if !running_at_start {
                    break;
                }
                continue;
            }
            Err(e) => panic!("taking a snapshot failed unexpectedly: {e:?}"),
        };
        snapshots += 1;
        let started = clock.now_nanos();
        let mut first: Option<Vec<Option<Vec<u8>>>> = None;
        let mut expired = false;
        loop {
            let running = writer.is_running();
            match read_all(&snapshot, &keys) {
                Ok(values) => {
                    reads += 1;
                    if running {
                        overlapped += 1;
                    }
                    match &first {
                        None => {
                            let seen = visible_commits(&values, total);
                            assert!(
                                seen >= newest,
                                "a snapshot went back from {newest} commits to {seen}"
                            );
                            newest = seen;
                            first = Some(values);
                        }
                        Some(expected) => assert_eq!(
                            &values, expected,
                            "a re-read of one snapshot returned different values"
                        ),
                    }
                }
                Err(Error::SnapshotTooOld) => {
                    expired = true;
                    expired_reads += 1;
                    break;
                }
                Err(e) => panic!("a snapshot read failed unexpectedly: {e:?}"),
            }
            if !running || clock.now_nanos() - started > hold_limit {
                break;
            }
        }
        if expired {
            expired_snapshots += 1;
            // An expired snapshot stays expired: reads fail, and so does ending it as a commit.
            for _ in 0..3 {
                assert!(
                    matches!(read_all(&snapshot, &keys), Err(Error::SnapshotTooOld)),
                    "an expired snapshot returned a value"
                );
            }
            assert!(
                matches!(snapshot.end(), Err(Error::SnapshotTooOld)),
                "an expired snapshot ended without SnapshotTooOld"
            );
        } else {
            snapshot.end().expect("a live snapshot ends cleanly");
        }
        if !running_at_start {
            break;
        }
    }
    eprintln!(
        "expiry: {snapshots} snapshots, {expired_snapshots} expired, {reads} reads ok, \
         {expired_reads} reads expired, {overlapped} reads while the writer ran, {conflicts} refused"
    );
    writer.finish();

    assert!(reads > 0, "no snapshot read succeeded");
    assert!(overlapped > 0, "no snapshot read overlapped the writer");
    assert!(
        expired_snapshots > 0,
        "no snapshot expired, so the expiry race was not exercised"
    );
    let last = reader.snapshot().expect("snapshot after the writer exits");
    let values = read_all(&last, &keys).expect("read after the writer exits");
    assert_eq!(visible_commits(&values, total), u64::from(EXPIRY_TRANSFERS));
}

/// Page size for the absent-key test. Small pages make a deeper tree, so each commit splits leaves.
const ABSENT_PAGE_SIZE: u32 = 4096;
/// Maximum transaction and snapshot age for the absent-key test, in milliseconds. Short, so that
/// snapshots expire while the writer keeps checkpointing.
// The reader's age limit. The test accepts every refused snapshot (conflict or SnapshotTooOld) and
// checks only that reads are never wrong. Expiry itself is pinned on the simulated clock in
// tests/snapshot_expiry.rs.
// 200 ms, not 50: a 200-key commit on a 2-vCPU runner can take longer than 50 ms, and the writer
// retries a commit that outlives the age, so a short age stopped the writer finishing.
const ABSENT_AGE_MS: u64 = 200;
/// Keys per commit in the absent-key test. Each commit writes one key in every slot, and each slot
/// is a separate region of the key space, so every commit touches leaves across the whole tree.
const ABSENT_SLOTS: u32 = 200;
/// Commits the absent-key writer makes after the base commit, which is commit 0.
const ABSENT_COMMITS: u32 = 60;
/// Keys read per slot beyond the bound in each pass. Each one is absent from any snapshot that was
/// taken before the bound was read.
const ABSENT_AHEAD: u32 = 3;
/// Wall-clock guard for the absent-key reader's loop, against a hung writer.
const ABSENT_DEADLINE: Duration = Duration::from_secs(60);
/// How long a reader waits after a refused snapshot. Without it, the readers' refusals starve the
/// writer on a 2-vCPU CI runner, so the writer does not finish inside `ABSENT_DEADLINE`.
const REFUSAL_BACKOFF: Duration = Duration::from_micros(100);

/// The key that commit `commit` writes in `slot`. Commit 0 is the base, present in every snapshot.
fn slot_key(slot: u32, commit: u32) -> Vec<u8> {
    format!("s{slot:04}c{commit:05}").into_bytes()
}

/// Name of the file where the absent-key writer records which commit is starting.
fn attempted_path(path: &str) -> String {
    format!("{path}-attempted")
}

/// Records that commit `n` is starting. The writer calls it before `begin`, so a commit numbered
/// above the value a reader saw has not started when the reader looked.
fn publish_attempted(path: &str, n: u32) {
    let tmp = format!("{path}-attempted-tmp");
    std::fs::write(&tmp, n.to_string()).expect("write attempted");
    std::fs::rename(&tmp, attempted_path(path)).expect("publish attempted");
}

/// The last commit number the writer published, or 0 before it publishes any.
fn read_attempted(path: &str) -> u32 {
    match std::fs::read_to_string(attempted_path(path)) {
        Ok(text) => text.trim().parse().expect("attempted is a number"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => panic!("read attempted: {e}"),
    }
}

/// Reads one key of the absent-key test. An expired snapshot returns `SnapshotTooOld`. Any other
/// error is a failure, and the panic names the kind of key that failed.
fn get_for_absent_test<V: Vfs>(
    snapshot: &Snapshot<V>,
    key: &[u8],
    kind: &str,
) -> Result<Option<Vec<u8>>, Error> {
    match snapshot.get(key) {
        Ok(value) => Ok(value),
        Err(Error::SnapshotTooOld) => Err(Error::SnapshotTooOld),
        Err(e) => panic!(
            "a read of {kind} key {} failed: {e:?}",
            String::from_utf8_lossy(key)
        ),
    }
}

/// Reads a key that every snapshot holds. It must hold the base balance. `None` is a wrong answer,
/// and so is any other value. An expired snapshot fails with `SnapshotTooOld`.
fn read_present<V: Vfs>(snapshot: &Snapshot<V>, key: &[u8]) -> Result<(), Error> {
    match get_for_absent_test(snapshot, key, "present")? {
        Some(value) => {
            assert_eq!(
                value,
                balance_bytes(0),
                "a key of the base commit holds a wrong value"
            );
            Ok(())
        }
        None => panic!(
            "a key present in every snapshot read as absent: {}",
            String::from_utf8_lossy(key)
        ),
    }
}

/// Reads a key that the snapshot does not hold. It must be `None`. Any value is a wrong answer. An
/// expired snapshot fails with `SnapshotTooOld`.
fn read_absent<V: Vfs>(snapshot: &Snapshot<V>, key: &[u8]) -> Result<(), Error> {
    match get_for_absent_test(snapshot, key, "absent")? {
        None => Ok(()),
        Some(value) => panic!(
            "an absent key read {value:?} from a snapshot that does not hold it: {}",
            String::from_utf8_lossy(key)
        ),
    }
}

/// One pass over the keys of one snapshot: every base key, then keys of commits numbered above
/// `bound`. The writer publishes `bound` before it begins a commit, so none of those commits had
/// started when the reader read `bound`, which is after the snapshot. Returns how many absent keys
/// the pass read.
fn read_round<V: Vfs>(snapshot: &Snapshot<V>, bound: u32, slots: u32) -> Result<u32, Error> {
    for slot in 0..slots {
        read_present(snapshot, &slot_key(slot, 0))?;
    }
    let mut absent = 0;
    for slot in 0..slots {
        for ahead in 0..ABSENT_AHEAD {
            read_absent(snapshot, &slot_key(slot, bound + 1 + ahead))?;
            absent += 1;
        }
    }
    Ok(absent)
}

/// Splits the leaves of one tree while a reader takes snapshots and reads keys that are absent
/// from them. Each read of an absent key is a descent with no value to check per chunk, so the
/// only check after such a descent is the post-read pin check. The writer checkpoints after each
/// commit, so snapshots expire while a descent runs. The reader asserts that a key every snapshot
/// holds is never read as absent, that an absent key is never read as a value, and that a snapshot
/// either answers or fails with `SnapshotTooOld`.
#[test]
#[allow(clippy::disallowed_methods)]
fn absent_key_reads_are_never_wrong_while_another_process_splits_the_tree_and_expires_snapshots() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(
        &OsVfs,
        &path,
        Options {
            page_size: ABSENT_PAGE_SIZE,
            max_transaction_age: Duration::from_millis(ABSENT_AGE_MS),
            ..Options::default()
        },
    )
    .unwrap();
    for slot in 0..ABSENT_SLOTS {
        db.put(&slot_key(slot, 0), &balance_bytes(0)).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);

    let mut writer = Worker::start(
        "child_absent_writer",
        "absent-writer",
        &path,
        ABSENT_COMMITS,
    );
    writer.await_ready();
    // Two cached pages, so each descent reads pages from the files rather than from memory.
    let reader = Database::open_read_only(
        &OsVfs,
        &path,
        Options {
            cache_pages: 2,
            ..Options::default()
        },
    )
    .unwrap();
    let clock = SystemClock::new();
    let started = clock.now_nanos();
    let hold_limit = 4 * Duration::from_millis(ABSENT_AGE_MS).as_nanos() as u64;

    let (mut snapshots, mut conflicts, mut rounds, mut overlapped) = (0u32, 0u32, 0u32, 0u32);
    let (mut absent_reads, mut expired_snapshots, mut expired_rounds) = (0u64, 0u32, 0u32);
    let ended_by_deadline = loop {
        // Read the writer's state before the snapshot, so the last cycle runs after it exits.
        let running_at_start = writer.is_running();
        let snapshot = match reader.snapshot() {
            Ok(snapshot) => snapshot,
            // A reader can expire under load (its age limit is ABSENT_AGE_MS), so SnapshotTooOld is a refused
            // snapshot, the same as a conflict.
            Err(Error::Conflict(_) | Error::SnapshotTooOld) => {
                conflicts += 1;
                if !running_at_start {
                    break false;
                }
                if clock.now_nanos() - started > ABSENT_DEADLINE.as_nanos() as u64 {
                    break true;
                }
                std::thread::sleep(REFUSAL_BACKOFF);
                continue;
            }
            Err(e) => panic!("taking a snapshot failed unexpectedly: {e:?}"),
        };
        snapshots += 1;
        let snapshot_started = clock.now_nanos();
        let mut expired = false;
        loop {
            let running = writer.is_running();
            match read_round(&snapshot, read_attempted(&path), ABSENT_SLOTS) {
                Ok(absent) => {
                    rounds += 1;
                    absent_reads += u64::from(absent);
                    if running {
                        overlapped += 1;
                    }
                }
                Err(Error::SnapshotTooOld) => {
                    expired = true;
                    expired_rounds += 1;
                    break;
                }
                Err(e) => panic!("a snapshot read failed unexpectedly: {e:?}"),
            }
            if !running || clock.now_nanos() - snapshot_started > hold_limit {
                break;
            }
        }
        if expired {
            expired_snapshots += 1;
            assert!(
                matches!(snapshot.end(), Err(Error::SnapshotTooOld)),
                "an expired snapshot ended without SnapshotTooOld"
            );
        } else {
            snapshot.end().expect("a live snapshot ends cleanly");
        }
        if !running_at_start {
            break false;
        }
        if clock.now_nanos() - started > ABSENT_DEADLINE.as_nanos() as u64 {
            break true;
        }
    };
    eprintln!(
        "absent: {snapshots} snapshots, {expired_snapshots} expired, {rounds} passes ok, \
         {absent_reads} absent keys read, {expired_rounds} passes expired, \
         {overlapped} passes while the writer ran, {conflicts} refused"
    );
    // Panicking here drops `writer`, which kills the hung child. `finish` would block on it.
    assert!(
        !ended_by_deadline,
        "the absent-key writer was still running after {ABSENT_DEADLINE:?}"
    );
    writer.finish();

    assert!(rounds > 0, "no pass over a snapshot succeeded");
    assert!(absent_reads > 0, "no absent key was read");
    assert!(overlapped > 0, "no pass overlapped the writer");
    assert!(
        expired_snapshots > 0,
        "no snapshot expired, so the expiry race was not exercised"
    );
    let last = reader.snapshot().expect("snapshot after the writer exits");
    for slot in 0..ABSENT_SLOTS {
        for commit in 0..=ABSENT_COMMITS {
            assert_eq!(
                last.get(&slot_key(slot, commit))
                    .expect("read after the writer exits"),
                Some(balance_bytes(u64::from(commit))),
                "slot {slot} commit {commit} after the writer exits"
            );
        }
    }
}

/// Keys per commit in the rewrite test. Fewer than the absent-key test, so one pass over a snapshot
/// is short enough to finish inside the age limit.
const REWRITE_SLOTS: u32 = 20;
/// Commits the rewrite writer makes after the base commit.
const REWRITE_COMMITS: u32 = 200;
/// Maximum transaction and snapshot age for the rewrite test, in milliseconds.
const REWRITE_AGE_MS: u64 = 200;
/// Pause before each page read of the rewrite test's reader. It keeps a read in progress across a
/// checkpoint, so the read can reach a page that the checkpoint has just rewritten. Only the data
/// file is paused.
const REWRITE_READ_PAUSE: Duration = Duration::from_micros(100);
/// Wall-clock guard for the rewrite reader's loop, against a hung writer.
const REWRITE_DEADLINE: Duration = Duration::from_secs(30);

/// A reader holds one snapshot at a time while another process commits and checkpoints, and every
/// page read of the reader is paused. Each checkpoint rewrites the leaves that the commit changed,
/// so a read that is in progress when the snapshot expires can reach a page written after its
/// snapshot. The reader asserts that every pass returns the values its snapshot holds, and that
/// the snapshot either answers or fails with `SnapshotTooOld`. A page past the snapshot must not
/// surface as any other error.
#[test]
fn reads_across_checkpoints_that_rewrite_pages_are_whole_or_too_old_in_another_process() {
    run_rewrite_scenario(false);
}

/// The rewrite scenario with every file paused, not only the data file. The reader's pause
/// then also covers the control file and both logs, so the writer's log copies can land
/// between the reader's steps while it starts a snapshot. A snapshot must not fail with an I/O
/// error in that case: the log moved, and the reader should start over on the new log.
#[test]
fn snapshots_start_while_every_file_is_paused_and_checkpoints_move_the_log() {
    run_rewrite_scenario(true);
}

/// Most `TransactionTooOld` refusals one writer commit takes before the child fails. A commit that
/// keeps exceeding the age limit fails here, instead of leaving the parent to wait for it.
const WRITER_ATTEMPTS: u32 = 10_000;
/// Wall-clock limit on the rewrite writer's wait for an overlapped reader pass.
const OVERLAP_WAIT: Duration = Duration::from_secs(30);

/// Name of the marker file the rewrite reader writes after its first pass that overlaps the writer.
fn overlap_path(path: &str) -> String {
    format!("{path}-overlap")
}

/// Records that a reader pass overlapped the writer.
fn publish_overlap(path: &str) {
    std::fs::write(overlap_path(path), b"1").expect("publish overlap");
}

/// Child: waits until the reader has published an overlapped pass, or fails after `OVERLAP_WAIT`.
fn await_overlap(path: &str) {
    let clock = SystemClock::new();
    let started = clock.now_nanos();
    while !std::path::Path::new(&overlap_path(path)).exists() {
        assert!(
            clock.now_nanos() - started <= OVERLAP_WAIT.as_nanos() as u64,
            "no reader pass overlapped the writer within {OVERLAP_WAIT:?}"
        );
        std::thread::yield_now();
    }
}

/// Runs the rewrite scenario. The reader pauses every file when `all_files_paused` is set, and
/// only the data file otherwise. See the two tests above.
fn run_rewrite_scenario(all_files_paused: bool) {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(
        &OsVfs,
        &path,
        Options {
            page_size: ABSENT_PAGE_SIZE,
            max_transaction_age: Duration::from_millis(REWRITE_AGE_MS),
            ..Options::default()
        },
    )
    .unwrap();
    for slot in 0..REWRITE_SLOTS {
        db.put(&slot_key(slot, 0), &balance_bytes(0)).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);

    let mut writer = Worker::start(
        "child_rewrite_writer",
        "rewrite-writer",
        &path,
        REWRITE_COMMITS,
    );
    writer.await_ready();
    let reader_vfs = if all_files_paused {
        Slow::all(OsVfs, REWRITE_READ_PAUSE)
    } else {
        Slow::new(OsVfs, REWRITE_READ_PAUSE, &path)
    };
    let reader = Database::open_read_only(
        &reader_vfs,
        &path,
        Options {
            cache_pages: 2,
            ..Options::default()
        },
    )
    .unwrap();
    let clock = SystemClock::new();
    let started = clock.now_nanos();
    let deadline = REWRITE_DEADLINE.as_nanos() as u64;
    let hold_limit = 4 * Duration::from_millis(REWRITE_AGE_MS).as_nanos() as u64;

    let (mut snapshots, mut passes, mut overlapped) = (0u32, 0u32, 0u32);
    let (mut absent_reads, mut expired_snapshots) = (0u64, 0u32);
    let ended_by_deadline = loop {
        // Read the writer's state before the snapshot, so the last cycle runs after it exits.
        let running_at_start = writer.is_running();
        let snapshot = match reader.snapshot() {
            Ok(snapshot) => snapshot,
            Err(Error::Conflict(_)) => {
                if !running_at_start {
                    break false;
                }
                if clock.now_nanos() - started > deadline {
                    break true;
                }
                std::thread::yield_now();
                continue;
            }
            // The pin expired while the header was reloaded: the same outcome as an expired read.
            Err(Error::SnapshotTooOld) => {
                expired_snapshots += 1;
                continue;
            }
            Err(e) => panic!("taking a snapshot failed unexpectedly: {e:?}"),
        };
        snapshots += 1;
        let snapshot_started = clock.now_nanos();
        let mut expired = false;
        loop {
            let running = writer.is_running();
            match read_round(&snapshot, read_attempted(&path), REWRITE_SLOTS) {
                Ok(absent) => {
                    passes += 1;
                    absent_reads += u64::from(absent);
                    if running {
                        overlapped += 1;
                        if overlapped == 1 {
                            publish_overlap(&path);
                        }
                    }
                }
                Err(Error::SnapshotTooOld) => {
                    expired = true;
                    break;
                }
                Err(e) => panic!("a snapshot read failed unexpectedly: {e:?}"),
            }
            if !running || clock.now_nanos() - snapshot_started > hold_limit {
                break;
            }
        }
        if expired {
            expired_snapshots += 1;
            assert!(
                matches!(snapshot.end(), Err(Error::SnapshotTooOld)),
                "an expired snapshot ended without SnapshotTooOld"
            );
        } else {
            snapshot.end().expect("a live snapshot ends cleanly");
        }
        if !running_at_start {
            break false;
        }
        if clock.now_nanos() - started > deadline {
            break true;
        }
    };
    eprintln!(
        "rewrite: {snapshots} snapshots, {expired_snapshots} expired, {passes} passes ok, \
         {absent_reads} absent keys read, {overlapped} passes while the writer ran"
    );
    if ended_by_deadline {
        // Diagnostics for a writer that does not exit: its exit status before the kill, then
        // whatever it printed to stdout after READY. The pipe closes only when the child is gone.
        let status = writer.process.try_wait().expect("poll the rewrite writer");
        writer.kill();
        let rest: Vec<String> = (&mut writer.stdout).lines().map_while(Result::ok).collect();
        panic!(
            "the rewrite writer was still running after {REWRITE_DEADLINE:?}; exit status before \
             the kill: {status:?}; its output after READY:\n{}",
            rest.join("\n")
        );
    }
    writer.finish();

    assert!(passes > 0, "no pass over a snapshot succeeded");
    assert!(absent_reads > 0, "no absent key was read");
    assert!(overlapped > 0, "no pass overlapped the writer");
    assert!(
        expired_snapshots > 0,
        "no snapshot expired, so the expiry race was not exercised"
    );
    let last = reader.snapshot().expect("snapshot after the writer exits");
    for slot in 0..REWRITE_SLOTS {
        for commit in 0..=REWRITE_COMMITS {
            assert_eq!(
                last.get(&slot_key(slot, commit))
                    .expect("read after the writer exits"),
                Some(balance_bytes(u64::from(commit))),
                "slot {slot} commit {commit} after the writer exits"
            );
        }
    }
}

/// Name of the file where the sequence writer records its progress.
fn progress_path(path: &str) -> String {
    format!("{path}-progress")
}

/// Records one progress report: a step number, which differs for every report, whether a
/// transaction is open, and the last round whose commit has returned. The file is replaced by
/// rename, so a reader never sees a partly written report.
fn publish_progress(path: &str, step: u64, open: bool, round: u64) {
    let tmp = format!("{path}-progress-tmp");
    let text = format!("{step} {} {round}", u8::from(open));
    std::fs::write(&tmp, text).expect("write progress");
    std::fs::rename(&tmp, progress_path(path)).expect("publish progress");
}

/// The last report as (step, open, round). Before the first report it is (0, false, 0).
fn read_progress(path: &str) -> (u64, bool, u64) {
    match std::fs::read_to_string(progress_path(path)) {
        Ok(text) => {
            let mut fields = text
                .split_whitespace()
                .map(|f| f.parse::<u64>().expect("progress field is a number"));
            let step = fields.next().expect("progress has a step");
            let open = fields.next().expect("progress has an open flag") == 1;
            let round = fields.next().expect("progress has a round");
            (step, open, round)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (0, false, 0),
        Err(e) => panic!("read progress: {e}"),
    }
}

/// Reads `seq` and `pending` from one new snapshot. The sequence writer sets both in every round.
fn seq_pair(reader: &ReadOnly<OsVfs>) -> Result<(u64, u64), Error> {
    let snapshot = reader.snapshot()?;
    let seq = balance_of(&snapshot.get(b"seq")?.expect("seq is in every snapshot"));
    let pending = balance_of(
        &snapshot
            .get(b"pending")?
            .expect("pending is in every snapshot"),
    );
    Ok((seq, pending))
}

/// Two transactions of one writer are open at once in each round: a long one writes `pending`,
/// a short one writes `seq` and commits while the long one is open, then the long one commits.
/// Every snapshot another process takes must show a whole round, so `seq` equals `pending`. A
/// safe LSN published while the long transaction is open shows the short transaction's `seq`
/// beside the old `pending`, so that is the check a broken gate fails. The reader also checks
/// three things. A snapshot taken while the writer reports a transaction open, with no report in
/// between, must be refused, since the safe LSN is zero then. Every round reported committed
/// before the snapshot began is visible. Snapshots never move backwards.
#[test]
fn snapshot_in_another_process_shows_whole_rounds_while_the_writer_holds_two_transactions_open() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"seq", &balance_bytes(0)).unwrap();
    db.put(b"pending", &balance_bytes(0)).unwrap();
    db.checkpoint().unwrap();
    drop(db);

    let mut writer = Worker::start("child_seq_writer", "seq-writer", &path, SEQ_ROUNDS);
    writer.await_ready();
    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();

    let (mut taken, mut overlapped, mut conflicts) = (0u32, 0u32, 0u32);
    let mut newest = 0u64;
    for _ in 0..MAX_SNAPSHOT_ATTEMPTS {
        let running = writer.is_running();
        // Read before the snapshot is taken: a round reported here had returned from commit, and
        // a transaction reported open here had begun.
        let before = read_progress(&path);
        match seq_pair(&reader) {
            Ok((seq, pending)) => {
                // If the report is unchanged after the snapshot, the transaction was open for the
                // whole time the snapshot was being taken, so the snapshot must have been refused.
                let after = read_progress(&path);
                assert!(
                    !(before.1 && after.0 == before.0),
                    "a snapshot succeeded while a transaction was open (report {before:?})"
                );
                assert_eq!(
                    seq, pending,
                    "a snapshot showed seq of round {seq} beside pending of round {pending}"
                );
                assert!(
                    seq >= before.2,
                    "a snapshot at round {seq} missed round {}, which had committed",
                    before.2
                );
                assert!(
                    seq >= newest,
                    "a snapshot went back from round {newest} to round {seq}"
                );
                newest = seq;
                taken += 1;
                if running {
                    overlapped += 1;
                }
            }
            Err(Error::Conflict(_)) => conflicts += 1,
            Err(e) => panic!("a snapshot failed with an unexpected error: {e:?}"),
        }
        if !running {
            break;
        }
    }
    eprintln!(
        "sequence: {taken} snapshots taken, {overlapped} while the writer ran, {conflicts} refused"
    );
    writer.finish();

    assert!(taken > 0, "no snapshot succeeded");
    assert!(overlapped > 0, "no snapshot overlapped the writer");
    assert!(
        conflicts > 0,
        "no snapshot was refused while the writer held a transaction"
    );
    let (seq, pending) = seq_pair(&reader).expect("snapshot after the writer exits");
    assert_eq!(
        (seq, pending),
        (u64::from(SEQ_ROUNDS), u64::from(SEQ_ROUNDS))
    );
}

#[test]
fn second_writer_is_refused_with_locked_while_another_process_holds_the_database() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    db.put(b"key", b"value").unwrap();
    drop(db);

    let mut holder = Worker::start("child_hold_writer", "hold-writer", &path, 0);
    holder.await_ready();
    let refused = Database::open(&OsVfs, &path, Options::default());
    assert!(
        matches!(refused, Err(Error::Locked)),
        "a second writer got {refused:?}, expected Locked"
    );
    holder.kill();

    let db =
        Database::open(&OsVfs, &path, Options::default()).expect("open once the holder is dead");
    assert_eq!(db.get(b"key").unwrap(), Some(b"value".to_vec()));
}

#[test]
fn writer_killed_mid_transaction_leaves_no_trace_of_it() {
    for round in 0..3 {
        let dir = TempDir::new().expect("temporary directory");
        let path = db_file(&dir);
        let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
        for i in 0..KEYS {
            db.put(&account(i), &balance_bytes(OPENING)).unwrap();
        }
        db.checkpoint().unwrap();
        drop(db);
        let before = std::fs::read(&path).unwrap();

        let mut writer = Worker::start("child_open_transaction", "open-transaction", &path, round);
        writer.await_ready();
        writer.kill();
        // The killed child's checkpoint, taken with its transaction open, must have written loser
        // versions into the data file. Otherwise recovery has nothing to undo and the test is empty.
        assert_ne!(
            std::fs::read(&path).unwrap(),
            before,
            "round {round}: the loser's changes never reached the data file"
        );

        let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
        for i in 0..KEYS {
            assert_eq!(
                db.get(&account(i)).unwrap(),
                Some(balance_bytes(OPENING)),
                "round {round}: committed balance {i} changed"
            );
        }
        for i in 0..LOSER_KEYS {
            let key = format!("loser{i:03}").into_bytes();
            assert_eq!(
                db.get(&key).unwrap(),
                None,
                "round {round}: loser key {i} survived"
            );
        }
        db.put(b"after", b"recovery").unwrap();
        assert_eq!(db.get(b"after").unwrap(), Some(b"recovery".to_vec()));
    }
}

#[test]
fn snapshot_keeps_its_values_across_another_process_commit_and_checkpoint() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    for i in 0..KEYS {
        db.put(&account(i), b"old").unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);

    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    let snapshot = reader.snapshot().unwrap();
    let data_before = std::fs::read(&path).unwrap();

    // The writer commits new values and checkpoints while the snapshot is open.
    Worker::start("child_overwrite", "overwrite", &path, 0).finish();

    for i in 0..KEYS {
        assert_eq!(
            snapshot.get(&account(i)).unwrap(),
            Some(b"old".to_vec()),
            "the open snapshot lost its value for key {i}"
        );
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        data_before,
        "a checkpoint wrote the data file while an older snapshot was open"
    );
    drop(snapshot);

    let fresh = reader.snapshot().unwrap();
    for i in 0..KEYS {
        assert_eq!(fresh.get(&account(i)).unwrap(), Some(b"new".to_vec()));
    }
}

/// Two read-write transactions in two processes cannot overlap, because only the lease holder may
/// write. The other way for a second process to see an open transaction is a snapshot, so this
/// test checks that a reader in another process is refused while a transaction is open, both
/// while the writer lives and after it dies, and that it is served once a writer reopens.
#[test]
fn reader_in_another_process_gets_no_snapshot_while_a_transaction_is_open() {
    let dir = TempDir::new().expect("temporary directory");
    let path = db_file(&dir);
    let db = Database::create(&OsVfs, &path, Options::default()).unwrap();
    for i in 0..KEYS {
        db.put(&account(i), &balance_bytes(OPENING)).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);

    let mut writer = Worker::start("child_open_transaction", "open-transaction", &path, 0);
    writer.await_ready();
    let reader = Database::open_read_only(&OsVfs, &path, Options::default())
        .expect("a reader opens beside a writer");
    assert!(
        matches!(reader.snapshot(), Err(Error::Conflict(_))),
        "a reader took a snapshot while another process had a transaction open"
    );
    writer.kill();

    // The writer died with its transaction open, so its safe point is still withdrawn.
    let reader = Database::open_read_only(&OsVfs, &path, Options::default())
        .expect("a reader opens after the writer dies");
    assert!(
        matches!(reader.snapshot(), Err(Error::Conflict(_))),
        "a reader took a snapshot before any writer reopened the database"
    );

    let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
    drop(db);
    let reader = Database::open_read_only(&OsVfs, &path, Options::default()).unwrap();
    let snapshot = reader
        .snapshot()
        .expect("a snapshot once a writer has reopened");
    for i in 0..KEYS {
        assert_eq!(
            snapshot.get(&account(i)).unwrap(),
            Some(balance_bytes(OPENING)),
            "account {i} in the snapshot"
        );
    }
}

/// Child: the bank writer. Moves money between accounts, one transaction per transfer, so the
/// total is constant after every commit.
#[test]
fn child_bank_writer() {
    if !role_is("bank-writer") {
        return;
    }
    let db = Database::open(&OsVfs, &child_path(), Options::default()).unwrap();
    println!("READY");
    let mut state: u64 = 0x5EED_1234_ABCD_0001;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    for n in 0..child_count() {
        let from = next() % u64::from(ACCOUNTS);
        let to = (from + 1 + next() % (u64::from(ACCOUNTS) - 1)) % u64::from(ACCOUNTS);
        let amount = next() % 50 + 1;
        let tx = db.begin().unwrap();
        let from_balance = balance_of(&tx.get(&account(from as u32)).unwrap().unwrap());
        if from_balance < amount {
            tx.rollback().unwrap();
            continue;
        }
        let to_balance = balance_of(&tx.get(&account(to as u32)).unwrap().unwrap());
        tx.put(&account(from as u32), &balance_bytes(from_balance - amount))
            .unwrap();
        tx.put(&account(to as u32), &balance_bytes(to_balance + amount))
            .unwrap();
        tx.commit().unwrap();
        if n % CHECKPOINT_EVERY == 0 {
            db.checkpoint().unwrap();
        }
    }
}

/// Child: holds the database open for writing until killed.
#[test]
fn child_hold_writer() {
    if !role_is("hold-writer") {
        return;
    }
    let _db = Database::open(&OsVfs, &child_path(), Options::default()).unwrap();
    println!("READY");
    park_until_killed();
}

/// Child: opens a transaction, checkpoints with it open, adds more, and waits to be killed.
#[test]
fn child_open_transaction() {
    if !role_is("open-transaction") {
        return;
    }
    let db = Database::open(&OsVfs, &child_path(), Options::default()).unwrap();
    let tx = db.begin().unwrap();
    for i in 0..5 {
        tx.put(&account(i), b"loser").unwrap();
    }
    for i in 0..LOSER_KEYS {
        tx.put(format!("loser{i:03}").as_bytes(), &[b'L'; 100])
            .unwrap();
    }
    db.checkpoint().unwrap();
    for i in 0..LOSER_KEYS {
        tx.put(format!("late{i:03}").as_bytes(), &[b'M'; 100])
            .unwrap();
    }
    println!("READY");
    park_until_killed();
}

/// Child: the sequence writer. Each round opens a long transaction that writes `pending`, then a
/// short one that writes `seq` and commits while the long one is open, then commits the long one.
/// It reports its progress at each step, and checkpoints every few rounds.
#[test]
fn child_seq_writer() {
    if !role_is("seq-writer") {
        return;
    }
    let path = child_path();
    let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
    println!("READY");
    let mut step = 0u64;
    for round in 1..=u64::from(child_count()) {
        let long = db.begin().unwrap();
        long.put(b"pending", &balance_bytes(round)).unwrap();
        // From here until the long commit starts, a transaction is open.
        step += 1;
        publish_progress(&path, step, true, round - 1);
        let short = db.begin().unwrap();
        short.put(b"seq", &balance_bytes(round)).unwrap();
        short.commit().unwrap();
        // The long commit is about to start, so the reader makes no claim about this step.
        step += 1;
        publish_progress(&path, step, false, round - 1);
        long.commit().unwrap();
        step += 1;
        publish_progress(&path, step, false, round);
        if round % u64::from(SEQ_CHECKPOINT_EVERY) == 0 {
            db.checkpoint().unwrap();
        }
    }
}

/// Child: the expiry writer. Each commit writes its log key and moves money, and the writer
/// checkpoints after every commit so that the reader's held snapshots expire. A transfer that
/// the age limit ends is retried, with the same amounts.
#[test]
fn child_expiry_writer() {
    if !role_is("expiry-writer") {
        return;
    }
    let db = Database::open(&OsVfs, &child_path(), Options::default()).unwrap();
    println!("READY");
    let mut state: u64 = 0x5EED_1234_ABCD_0002;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    for n in 0..child_count() {
        let from = (next() % u64::from(ACCOUNTS)) as u32;
        let to = ((u64::from(from) + 1 + next() % (u64::from(ACCOUNTS) - 1)) % u64::from(ACCOUNTS))
            as u32;
        let amount = next() % 50 + 1;
        loop {
            match expiry_transfer(&db, n, from, to, amount) {
                Ok(()) => break,
                Err(Error::TransactionTooOld) => continue,
                Err(e) => panic!("the writer failed unexpectedly: {e:?}"),
            }
        }
        // Each checkpoint expires the readers held past the age limit, so checkpointing after every
        // commit brings each expiry close to the moment it is due.
        db.checkpoint().unwrap();
    }
}

/// One expiry-writer commit: writes log key `n`, and moves `amount` if `from` can pay it.
fn expiry_transfer(
    db: &Database<OsVfs>,
    n: u32,
    from: u32,
    to: u32,
    amount: u64,
) -> Result<(), Error> {
    let tx = db.begin()?;
    tx.put(&log_key(n), &balance_bytes(u64::from(n)))?;
    let from_balance = balance_of(&tx.get(&account(from))?.expect("account exists"));
    if from_balance >= amount {
        let to_balance = balance_of(&tx.get(&account(to))?.expect("account exists"));
        tx.put(&account(from), &balance_bytes(from_balance - amount))?;
        tx.put(&account(to), &balance_bytes(to_balance + amount))?;
    }
    tx.commit()
}

/// Child: the absent-key writer. Each commit writes one key in every slot, so the tree splits
/// across its whole width. It publishes the commit number before the commit begins, retries a
/// commit that the age limit ends, and checkpoints after every commit so snapshots expire.
#[test]
fn child_absent_writer() {
    if !role_is("absent-writer") {
        return;
    }
    let path = child_path();
    let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
    println!("READY");
    let clock = SystemClock::new();
    let (mut retries, mut slowest_failed, mut slowest_checkpoint) = (0u32, 0u64, 0u64);
    for n in 1..=child_count() {
        publish_attempted(&path, n);
        let mut refusals = 0u32;
        loop {
            let attempt = clock.now_nanos();
            match absent_commit(&db, n, ABSENT_SLOTS) {
                Ok(()) => break,
                Err(Error::TransactionTooOld) => {
                    retries += 1;
                    refusals += 1;
                    assert!(
                        refusals < WRITER_ATTEMPTS,
                        "commit {n} was refused as too old {WRITER_ATTEMPTS} times in a row"
                    );
                    slowest_failed = slowest_failed.max(clock.now_nanos() - attempt);
                }
                Err(e) => panic!("the absent-key writer failed unexpectedly: {e:?}"),
            }
        }
        let checkpoint = clock.now_nanos();
        db.checkpoint().unwrap();
        slowest_checkpoint = slowest_checkpoint.max(clock.now_nanos() - checkpoint);
    }
    eprintln!(
        "absent writer: {retries} commits retried after TransactionTooOld, \
         slowest failed attempt {} ms, slowest checkpoint {} ms",
        slowest_failed / 1_000_000,
        slowest_checkpoint / 1_000_000
    );
}

/// One absent-key writer commit: writes commit `n` in every slot.
fn absent_commit(db: &Database<OsVfs>, n: u32, slots: u32) -> Result<(), Error> {
    let tx = db.begin()?;
    for slot in 0..slots {
        tx.put(&slot_key(slot, n), &balance_bytes(u64::from(n)))?;
    }
    tx.commit()
}

/// Child: overwrites every key in one committed transaction, then checkpoints.
#[test]
fn child_rewrite_writer() {
    if !role_is("rewrite-writer") {
        return;
    }
    let path = child_path();
    let db = Database::open(&OsVfs, &path, Options::default()).unwrap();
    println!("READY");
    let mut retries = 0u32;
    for n in 1..=child_count() {
        if n == 2 {
            // Hold the writer between commits until the reader has a pass that overlapped it, so the
            // overlap check does not depend on how fast this machine runs the writer.
            await_overlap(&path);
        }
        publish_attempted(&path, n);
        let mut refusals = 0u32;
        loop {
            match absent_commit(&db, n, REWRITE_SLOTS) {
                Ok(()) => break,
                Err(Error::TransactionTooOld) => {
                    retries += 1;
                    refusals += 1;
                    assert!(
                        refusals < WRITER_ATTEMPTS,
                        "commit {n} was refused as too old {WRITER_ATTEMPTS} times in a row"
                    );
                }
                Err(e) => panic!("the rewrite writer failed unexpectedly: {e:?}"),
            }
        }
        db.checkpoint().unwrap();
    }
    eprintln!("rewrite writer: {retries} commits retried after TransactionTooOld");
    drop(db);
    eprintln!("rewrite writer: database closed");
    // Exit here rather than return to the test harness. On Windows CI the harness did not report
    // this child's result after the function returned, so the child never exited.
    std::process::exit(0);
}

#[test]
fn child_overwrite() {
    if !role_is("overwrite") {
        return;
    }
    let db = Database::open(&OsVfs, &child_path(), Options::default()).unwrap();
    let tx = db.begin().unwrap();
    for i in 0..KEYS {
        tx.put(&account(i), b"new").unwrap();
    }
    tx.commit().unwrap();
    db.checkpoint().unwrap();
}
