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

use roomdb::{Database, Error, Options, OsVfs, ReadOnly, Snapshot, SystemClock};
use roomdb_common::Clock;
use tempfile::TempDir;

const ROLE_VAR: &str = "ROOMDB_MP_ROLE";
const PATH_VAR: &str = "ROOMDB_MP_PATH";
const COUNT_VAR: &str = "ROOMDB_MP_COUNT";

const ACCOUNTS: u32 = 8;
const OPENING: u64 = 1_000;
/// Transfers the bank writer makes. Each one is a commit, and macOS flushes every commit fully.
const TRANSFERS: u32 = 200;
/// The writer checkpoints this often, so readers get windows with no write transaction open.
const CHECKPOINT_EVERY: u32 = 10;
/// Snapshot attempts a reader makes before it gives up on a writer that is still running. It is a
/// guard against a hung writer, not a budget. A refused attempt is cheap, so 100,000 attempts end
/// within about 50 ms, while the bank writer runs for about 1.4 s alone and several seconds in the
/// full binary. At 100,000 the bank reader gave up with the writer still running in every bank-only
/// run, and in 4 of 6 full runs it had no snapshot at all. At 10,000,000 the cap is still reached
/// in the full binary, with the expiry test running beside it: 2 of 4 runs used exactly the cap.
/// The invariant is still checked on every snapshot taken, but those runs cover less of the writer.
const MAX_SNAPSHOT_ATTEMPTS: u32 = 10_000_000;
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
        .join("mp.room")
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

    let (mut taken, mut overlapped, mut conflicts) = (0u32, 0u32, 0u32);
    for _ in 0..MAX_SNAPSHOT_ATTEMPTS {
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
            break;
        }
    }
    eprintln!(
        "bank: {taken} snapshots taken, {overlapped} while the writer ran, {conflicts} retries"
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
            Err(Error::Conflict(_)) => {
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

/// Child: overwrites every key in one committed transaction, then checkpoints.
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
