//! Real-thread tests for the public facade.
//!
//! Each test runs several OS threads against one database through `OsVfs`. The threads are
//! started with `std::thread::scope`, so they borrow the test's locals and are joined before the
//! test returns, and a panic in any of them fails the test.
//!
//! Scheduling belongs to the operating system, so these tests assert invariants that must hold
//! under every interleaving. They never wait by sleeping: a thread that must retry yields and
//! tries again, and a test that waits for other threads loops over a counter.
//!
//! `clippy.toml` disallows `std::thread::spawn` for the workspace, because spawning is meant to go
//! through a scheduler. These tests exist to run real threads, so the lint is allowed for this file
//! only.
#![allow(clippy::disallowed_methods)]

use std::sync::Barrier;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;

use roomdb::{Database, Error, Options, OsVfs, Result};
use roomdb_testutil::TempDir;

const ACCOUNTS: u32 = 6;
const OPENING: u64 = 1_000;
const TOTAL: u64 = OPENING * ACCOUNTS as u64;
const THREADS: u32 = 4;
const TRANSFERS_PER_THREAD: u32 = 100;
const DISJOINT_WRITES_PER_THREAD: u32 = 50;
/// Snapshots the reader must complete after every writer has finished.
const MIN_SNAPSHOTS: usize = 5;
/// Failed attempts a single operation may make before the test gives up. A livelock then fails
/// the test instead of hanging it.
const MAX_ATTEMPTS: u32 = 1_000_000;

fn db_path(dir: &TempDir) -> String {
    dir.path()
        .join("threads.roomdb")
        .to_str()
        .expect("temporary path is UTF-8")
        .to_owned()
}

fn account(i: u32) -> Vec<u8> {
    format!("acct{i:03}").into_bytes()
}

fn encode(amount: u64) -> Vec<u8> {
    amount.to_be_bytes().to_vec()
}

fn decode(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("balance is eight bytes"))
}

/// Creates a database with every account at the opening balance.
fn create_bank(dir: &TempDir) -> Database<OsVfs> {
    let db = Database::create(&OsVfs, &db_path(dir), Options::default()).expect("create");
    for i in 0..ACCOUNTS {
        db.put(&account(i), &encode(OPENING)).expect("seed account");
    }
    db.checkpoint().expect("checkpoint");
    db
}

/// Sums every account through `read`, which is a database or a snapshot.
fn sum_accounts(read: impl Fn(&[u8]) -> Result<Option<Vec<u8>>>) -> Result<u64> {
    let mut total = 0;
    for i in 0..ACCOUNTS {
        let bytes = read(&account(i))?.unwrap_or_else(|| panic!("account {i} is missing"));
        total += decode(&bytes);
    }
    Ok(total)
}

/// Moves `amount` between two accounts in one serializable transaction. Returns `false`, with
/// nothing written, when the source balance is too small.
fn transfer(db: &Database<OsVfs>, from: u32, to: u32, amount: u64) -> Result<bool> {
    let tx = db.begin()?;
    let from_balance = decode(&tx.get(&account(from))?.expect("source account exists"));
    if from_balance < amount {
        tx.rollback()?;
        return Ok(false);
    }
    let to_balance = decode(&tx.get(&account(to))?.expect("destination account exists"));
    tx.put(&account(from), &encode(from_balance - amount))?;
    tx.put(&account(to), &encode(to_balance + amount))?;
    tx.commit()?;
    Ok(true)
}

/// Runs `op` until it stops failing with a retryable error, yielding between attempts. Returns
/// the successful value and the number of attempts that failed first.
fn until_done<T>(mut op: impl FnMut() -> Result<T>) -> (T, u32) {
    let mut retries = 0;
    loop {
        match op() {
            Ok(value) => return (value, retries),
            Err(Error::Conflict(_) | Error::TransactionTooOld) => {
                retries += 1;
                assert!(retries < MAX_ATTEMPTS, "gave up after {retries} retries");
                thread::yield_now();
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
}

/// A small deterministic generator, so each thread's choices depend only on its seed.
fn next_draw(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

/// Per-run counters, indexed by the constants below.
type Counts = [AtomicU64; 3];
const COMMITTED: usize = 0;
const DECLINED: usize = 1;
const RETRIES: usize = 2;

/// One writer thread: random transfers, each retried until it commits or is declined.
fn transfer_loop(db: &Database<OsVfs>, seed: u64, counts: &Counts) {
    let mut rng = seed;
    for _ in 0..TRANSFERS_PER_THREAD {
        let from = (next_draw(&mut rng) % u64::from(ACCOUNTS)) as u32;
        let to = (from + 1 + (next_draw(&mut rng) % u64::from(ACCOUNTS - 1)) as u32) % ACCOUNTS;
        let amount = next_draw(&mut rng) % 50 + 1;
        let (moved, retries) = until_done(|| transfer(db, from, to, amount));
        if moved {
            counts[COMMITTED].fetch_add(1, Ordering::Relaxed);
        } else {
            counts[DECLINED].fetch_add(1, Ordering::Relaxed);
        }
        counts[RETRIES].fetch_add(u64::from(retries), Ordering::Relaxed);
    }
}

#[test]
fn serializable_transfers_keep_the_total_and_every_snapshot_sums_to_it() {
    let dir = TempDir::new().expect("temporary directory");
    let db = create_bank(&dir);
    let counts = Counts::default();
    let finished = AtomicUsize::new(0);
    let snapshots = AtomicUsize::new(0);

    thread::scope(|s| {
        for t in 0..THREADS {
            let db = db.clone();
            let (counts, finished) = (&counts, &finished);
            s.spawn(move || {
                transfer_loop(&db, u64::from(t) + 1, counts);
                finished.fetch_add(1, Ordering::SeqCst);
            });
        }
        // Takes snapshots while the transfers run. It stops after the last writer finishes, and
        // it takes at least one snapshot either way.
        s.spawn(|| {
            loop {
                let writers_done = finished.load(Ordering::SeqCst) == THREADS as usize;
                let snapshot = db.snapshot().expect("snapshot");
                let total = sum_accounts(|key| snapshot.get(key)).expect("snapshot read");
                assert_eq!(total, TOTAL, "a snapshot saw a partial transfer");
                snapshots.fetch_add(1, Ordering::Relaxed);
                if writers_done {
                    break;
                }
                thread::yield_now();
            }
        });
    });

    let total = sum_accounts(|key| db.get(key)).expect("read after the run");
    assert_eq!(total, TOTAL, "the total changed after the run");

    let committed = counts[COMMITTED].load(Ordering::Relaxed);
    let declined = counts[DECLINED].load(Ordering::Relaxed);
    assert_eq!(
        committed + declined,
        u64::from(THREADS * TRANSFERS_PER_THREAD),
        "every transfer either committed or was declined"
    );
    assert!(committed > 0, "no transfer committed");
    eprintln!(
        "serializable: {committed} committed, {declined} declined, {} retries, {} snapshots",
        counts[RETRIES].load(Ordering::Relaxed),
        snapshots.load(Ordering::Relaxed),
    );
}

#[test]
fn writers_on_disjoint_keys_run_concurrently_and_all_commit() {
    let dir = TempDir::new().expect("temporary directory");
    let db = Database::create(&OsVfs, &db_path(&dir), Options::default()).expect("create");
    let start = Barrier::new(THREADS as usize);

    thread::scope(|s| {
        for t in 0..THREADS {
            let db = db.clone();
            let start = &start;
            s.spawn(move || {
                let counter = format!("counter{t:02}").into_bytes();
                start.wait();
                for n in 0..DISJOINT_WRITES_PER_THREAD {
                    // Each transaction reads and rewrites this thread's counter and adds one
                    // row. No key is shared with another thread, so no commit may fail.
                    let tx = db.begin().expect("begin");
                    let seen = tx
                        .get(&counter)
                        .expect("read counter")
                        .map_or(0, |b| decode(&b));
                    tx.put(&counter, &encode(seen + 1)).expect("write counter");
                    tx.put(format!("row{t:02}-{n:04}").as_bytes(), b"row")
                        .expect("write row");
                    tx.commit().expect("commit on disjoint keys");
                }
            });
        }
    });

    for t in 0..THREADS {
        let counter = format!("counter{t:02}").into_bytes();
        assert_eq!(
            db.get(&counter).expect("read counter"),
            Some(encode(u64::from(DISJOINT_WRITES_PER_THREAD))),
            "thread {t} lost an increment"
        );
        for n in 0..DISJOINT_WRITES_PER_THREAD {
            let row = format!("row{t:02}-{n:04}").into_bytes();
            assert_eq!(
                db.get(&row).expect("read row"),
                Some(b"row".to_vec()),
                "thread {t} lost row {n}"
            );
        }
    }
}

#[test]
fn read_only_handle_sees_the_total_while_writers_commit() {
    let dir = TempDir::new().expect("temporary directory");
    let db = create_bank(&dir);
    let reader = Database::open_read_only(&OsVfs, &db_path(&dir), Options::default())
        .expect("open read-only");
    let counts = Counts::default();
    let finished = AtomicUsize::new(0);
    let start = Barrier::new(THREADS as usize + 1);
    let snapshots = AtomicUsize::new(0);
    let overlapped = AtomicUsize::new(0);
    let conflicts = AtomicU64::new(0);

    thread::scope(|s| {
        for t in 0..THREADS {
            let db = db.clone();
            let (counts, finished, start) = (&counts, &finished, &start);
            s.spawn(move || {
                start.wait();
                transfer_loop(&db, u64::from(t) + 100, counts);
                finished.fetch_add(1, Ordering::SeqCst);
            });
        }
        // The read-only handle takes snapshots only when no writer transaction is open, so it
        // retries on Conflict. The loop ends when the writers finish, because they do bounded
        // work and each of their own operations is bounded. Once every writer has finished, a
        // conflict would be a bug.
        s.spawn(|| {
            start.wait();
            let (mut successes, mut during) = (0, 0);
            loop {
                let writers_done = finished.load(Ordering::SeqCst) == THREADS as usize;
                match reader.snapshot() {
                    Ok(snapshot) => {
                        let total = sum_accounts(|key| snapshot.get(key)).expect("snapshot read");
                        assert_eq!(total, TOTAL, "a read-only snapshot saw a partial transfer");
                        successes += 1;
                        if !writers_done {
                            during += 1;
                        }
                        if writers_done && successes >= MIN_SNAPSHOTS {
                            break;
                        }
                    }
                    Err(Error::Conflict(_)) => {
                        assert!(
                            !writers_done,
                            "a snapshot conflicted after every writer had finished"
                        );
                        conflicts.fetch_add(1, Ordering::Relaxed);
                        thread::yield_now();
                    }
                    Err(other) => panic!("unexpected snapshot error: {other:?}"),
                }
            }
            snapshots.store(successes, Ordering::Relaxed);
            overlapped.store(during, Ordering::Relaxed);
        });
    });

    let total = sum_accounts(|key| db.get(key)).expect("read after the run");
    assert_eq!(total, TOTAL, "the total changed after the run");
    eprintln!(
        "read-only: {} snapshots ({} while writers ran), {} conflicts, {} transfers committed, {} retries",
        snapshots.load(Ordering::Relaxed),
        overlapped.load(Ordering::Relaxed),
        conflicts.load(Ordering::Relaxed),
        counts[COMMITTED].load(Ordering::Relaxed),
        counts[RETRIES].load(Ordering::Relaxed),
    );
}
