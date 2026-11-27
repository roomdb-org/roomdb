# RoomDB: instructions for agents

RoomDB is an ACID-compliant transactional relational database written in Rust. Version 1 is an
embedded library. Status as of 2026-11-27 is in [Status](#status). The main design doc is kept
outside the repo. Two design notes live in `docs/`: `docs/reader-age-limit.md` and
`docs/log-truncation.md`.

## Decisions

These come from the design doc. Where the code does not yet match, [Status](#status) says so.

- **Deployment.** v1 is an embedded library only. v2 adds a server with a RoomDB-native wire
  protocol, not PostgreSQL's. Framing, pipelining, auth and TLS are designed after v1 ships.
- **Public API.** Rust only for v1. Public types stay handle-shaped so a C API can be added later.
- **Multi-process access.** Several processes may open one database file. All of them read
  concurrently. One process at a time holds the write lease and may run many write transactions.
- **Isolation.** Each read-write transaction picks serializable (SSI, the default), snapshot, or
  read committed. SSI is built for transactions in one process. See
  `docs/serializable-isolation.md` for the guarantees of each level.
- **Page size.** Set at creation, a power of two from 4 KiB to 64 KiB, stored in the file header.
  Default 8 KiB.
- **Platforms.** Linux is tier 1, and macOS is supported for v1. Windows comes later, behind the
  `Vfs` trait.
- **Version storage.** The newest version of a row is kept in place. Older versions go to an
  undo log that is logged in the WAL.
- **Undo retention.** The default maximum transaction age is 10 minutes, and older transactions
  abort. Undo growing past 1 GiB should raise an alert. Both limits are configurable.
- **SQL.** Parsing uses sqlparser-rs v0.64.0, pinned, with a custom RoomDB dialect, lowered into RoomDB's own AST. Constructs outside the v1 subset are refused by name. Unquoted identifiers fold to lowercase; quoted identifiers keep their case. `1abc` (an unquoted name starting with a digit), `0x1F`, `0o17` and `0b101` (non-decimal integers), and `ORDER BY ALL` are refused. HAVING, DISTINCT, OFFSET, IN, BETWEEN, CASE, CAST and aggregates are supported by the executor, in M4 phase 3. LIKE and string aliases stay refused.
- **Write conflicts.** A write to a key another open transaction holds fails at once with `Error::Conflict`. Writes never wait, so there is no deadlock detection in v1. Callers retry. The SQL layer reports this as a retryable error.
- **Range reads.** Range iteration is built in M4 phase 2, with the SQL executor. It is not an M1 item.
- **Cross-process cache coherence.** Readers in other processes use a WAL-based snapshot path.
  The writer does not write dirty pages except at checkpoints, and a checkpoint waits for readers
  older than it. See `docs/reader-age-limit.md` and `docs/log-truncation.md`.
- **Reader and transaction age.** One per-database limit, stored in the header, default 10
  minutes. The writer expires readers and rolls back writer transactions older than it.

## Architecture

| Crate | Role |
|---|---|
| `crates/roomdb-common` | `Vfs` and `VfsFile` traits, `Error`, and the `Clock`, `Rng` and `Task` traits |
| `crates/roomdb-storage` | Pager, WAL, control file, engine, B+tree, coordination, and the OS backend (`os.rs`, `os_vfs.rs`, `os_file.rs`, `os_region.rs`, `system_clock.rs`) |
| `crates/roomdb-sim` | Deterministic simulator: `SimVfs`, crash modes, `SplitMix64`, `SimClock` |
| `crates/roomdb` | Public facade: `Database`, `Transaction`, `Snapshot`, `ReadOnly`, `Options` |

Files for one database at `path`: `path` (data), `path-wal` and `path-wal-b` (two log files;
the active one is named by the control file), `path-ctl` (control file), `path-lock` (write
lease), `path-shm` (coordination region), and `path-slot-N` for N in 0..64. Each open handle holds
one lock, on its own slot file. A handle opens another slot file only to claim it or to probe its
liveness, so a reader holds about five files. At most 64 handles can be open at once per database,
and a 65th fails with `TooManyProcesses`.

Mechanisms the code relies on:

- The WAL rule: a page is written only after its log records are durable.
- Frames are `len u32`, `crc32c u32`, payload. An LSN is the byte position in the log.
- Recovery is ARIES-style. Redo uses the page LSN. Full-page images are logged after each
  checkpoint so torn writes can be repaired.
- Undo is logical: restore the old value for a key. Compensation records mark finished undos.
- The control file has two alternating slots, each with a checksum.
- Locks are whole-file `flock`. The lease is `path-lock`, and each slot has its own file. The
  kernel frees a lock when its process dies.
- The coordination region holds the stable LSN, the safe LSN, two horizons, and per-slot snapshot
  words, all as atomics. The stable LSN is published only after the log is durable. A read-only
  handle in another process takes its snapshots only at the safe LSN, which is zero while any
  read-write transaction is open. See
  `docs/reader-age-limit.md`, "Safe snapshots". The writer raises a data-written word to the log
  end before it flushes pages, and a new pin above that word is refused.
- The data file changes only at checkpoints (no steal). A checkpoint writes nothing while a
  reader in another process is older than it.
- A checkpoint copies the live log tail into the inactive log file, then the control file names
  it. The copy costs no more than the span it cuts away. Log positions never change. A read-only
  snapshot start reads the control file before and after its attempt, and retries if the
  checkpoint field changed, up to 100 attempts and then `Conflict`.
- The checkpoint record carries the commit table, so recovery and readers do not need the log
  older than the cut for commit status.
- Purge runs as one transaction. It freezes old writers, prunes the commit table, and frees
  undo pages.

## Working rules

- **Commits.** Commit only when the user asks. Use the message format
  `M3 (slice N): summary`, with a body that says what changed and what is not tested. Number
  slices from the last commit in `git log`. End each message with
  `Co-Authored-By: Claude Haiku 5.5 <noreply@anthropic.com>`.
- **Milestones.** M1 is storage, M2 is the WAL and recovery, and M3 is MVCC and concurrency.
  Each slice is committed separately when asked.
- **Design doc.** When a decision changes, update the doc in the same pass. Record what is
  built and what is not.
- **Tests.** Write model tests (proptest) and targeted tests. Check that tests catch bugs with
  mutation checks: break one rule on purpose, confirm a test fails, restore the file from a
  backup, and confirm the restore. Report mutation results as they are, including ones that
  survive. Say which behaviour is untested.
- **Honest reporting.** If a test fails, report the output. If a step was skipped, say so. Do
  not describe a case as tested unless a test covers it.
- **Privacy.** Do not put the user's name, email, or project details into external requests.

## Code rules

- **Toolchain.** `rust-toolchain.toml` pins Rust 1.100.0 with clippy and rustfmt. Edition 2024,
  resolver 3.
- **Lints.** `unsafe_code` is denied workspace-wide. `roomdb-storage` and `roomdb-sim` forbid or
  deny it at the crate root. `unsafe` appears only in `crates/roomdb-storage/src/os.rs` and
  `os_region.rs`, for `flock`, `mmap`, `munmap` and `clock_gettime`, each with a `SAFETY:` comment.
- **Determinism.** `clippy.toml` disallows `std::fs::File::open`, `File::create`,
  `remove_file`, `Instant::now`, `SystemTime::now`, `thread::spawn`, `thread::sleep`, and the
  `HashMap` and `HashSet` types. Use `BTreeMap` and `BTreeSet`. Only the OS backend may touch the OS
  directly: `os.rs`, `os_vfs.rs`, `os_file.rs`, `os_region.rs` and `system_clock.rs` in
  `roomdb-storage`. Each carries a module-level `allow`.
- **Layout.** Each source file declares at most one struct, with its `impl` blocks. The file is
  named after the struct in snake_case (`Pager` in `pager.rs`, `SimVfs` in `sim_vfs.rs`). All
  source files sit flat in their crate's `src` directory. Enums, traits and free functions may
  share a file with a struct. Test-only helper structs get their own `#[cfg(test)]` file in the
  same flat directory.
- **Test code.** Unit tests for a struct go in `{struct_name}_tests.rs`, beside its source file.
  The source file declares them as `#[cfg(test)] #[path = "{struct_name}_tests.rs"] mod tests;`,
  so the tests are a child module and can use the file's private items. A file with no struct
  uses `{file_stem}_tests.rs`. A test goes with the struct whose public method it calls, so a
  test that drives several structs belongs to the one at the top of the call. Integration tests under `crates/*/tests/` exercise the public API
  and stay there. Each of those files still declares at most one struct.
- **Simulation.** Tests open several `BTree` handles on one `SimVfs` to act as several
  processes. Simulation tests do not use threads. Use `SimVfs::crash` for crashes and
  `advance_clock` for time.
- **Dependencies.** External crates are declared once in the root `[workspace.dependencies]`.
  Member crates inherit them with `workspace = true`. Internal crates are path dependencies.
- **Commands.** Before committing, run `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`.
  `cargo test` accepts one name filter per run, so run filtered tests one at a time.
- **macOS shell.** `sed -i` needs an empty suffix argument (`sed -i ''`). Prefer a small Python
  script for multi-line edits.

## Status

**M3 is closed** (2026-11-27). The gate is the isolation checker. The known limits are listed
under Not built and Tested only in part below, and in the design doc, which records them as
carried out of M3.

**Built** (storage unless noted): pager with checksums; WAL with ARIES-style recovery; control
file; clustered B+tree with keys up to page/8, values up to 16 MiB, values above page/4 kept in overflow chains, streamed chunk by chunk by `get_chunks`; exclusive key locks for writes with no-wait conflicts; serializable snapshot isolation for
in-process transactions, with snapshot and read committed levels chosen per transaction by
`begin_with` (`Error::Conflict` on refusal); tuple headers and an undo store; snapshot reads
that walk undo chains; purge; the write lease; the coordination region with per-slot liveness;
read-only handles that rebuild pages from the data file and the log, with safe snapshots and
several open snapshots per handle; a no-steal data file
written at checkpoints; free pages at the end of the data file are returned at a checkpoint that
runs with no transaction open in the process (the trim is logged, then the file is cut; see
`reclaim_tail` in `engine.rs`), and purge frees the whole undo chain when nothing in it is reachable; a reader and transaction age limit stored in the header (format version
3); an undo size counter with a 1 GiB alert (`Database::undo_over_alert`, pull-based) and automatic purge at 512 MiB, and undo bytes on read-only handles (`ReadOnly::undo_bytes`, read from the snapshot being read, with no alert); log truncation by copy-forward; the commit table carried in checkpoint records; the facade
(`Database`, `Transaction`, `Snapshot`, `ReadOnly`); the transactional catalog in `roomdb-sql`
(`StoredCatalog`, `create_table`, `drop_table`, `create_index`, `drop_index`, `list_tables`,
`list_indexes`): table and index rows under the reserved byte `0xff`, each with an id from one
counter (a committed id is never reused), changed in the caller's transaction, read by point reads through that
transaction's visibility. The row layer (`insert_row`, `get_row`, `update_row`, `delete_row`,
`scan_table`, `index_scan`, `create_index`) keeps a row under its table id and each index entry under
its index id, in the same transaction. DROP TABLE and DROP INDEX delete those keys in the same
transaction. Values are INTEGER, REAL, TEXT, BLOB and BOOLEAN. A NULL indexed value is indexed and
sorts first. UNIQUE and NOT NULL are checked by the row layer on each write. UNIQUE holds at every
isolation level, because a unique value with no NULL is its own index key. The index entry layout
is in `row_index.rs`: a unique non-NULL entry is keyed by index id and the encoded values, with the
encoded primary key as its value. Every other entry is keyed by index id, the encoded values and
the encoded primary key, with an empty value. A unique insert point-reads the key and returns
`DuplicateUnique` for a visible entry. A key held by another open transaction is refused with
`Conflict` by the tree's write rules.
Constraints (catalog format version 3): a table row stores its UNIQUE, FOREIGN KEY and CHECK
constraints, and the names of the tables whose foreign keys reference it. CREATE TABLE creates the
index that each constraint needs: a unique index for UNIQUE, and a non-unique index on the
referencing columns for a foreign key. A foreign key's referenced columns must be the primary key or
the columns of a unique index of the parent. DROP TABLE refuses a table that another table
references, and DROP INDEX refuses an index that a constraint needs. A write statement checks its
constraints at its end (`statement_check.rs`), after its own writes. A foreign key is checked on
each written row by a point read of the parent key, and a NULL in a referencing column satisfies
it. A changed or removed parent key is checked at the end: NO ACTION and RESTRICT refuse it while a
row still references the old key, and a key that comes back is allowed. CASCADE and SET NULL act
on the referencing rows, which are found before the statement's cascade writes, and the rows
those writes change are checked in turn. CHECK is evaluated on each written row, and NULL passes.

**Not built:**

- Serializability across isolation levels. A serializable transaction is serializable only
  against other serializable transactions: write skew with a snapshot or read-committed
  transaction is allowed.
- Range reads are built: `BTree::range` returns a cursor, and a serializable scan records its
  range in the SSI tracker before its first read, so a phantom inserted into a scanned range is
  refused like a point-read dependency. Snapshot and read-committed scans record no range, and
  reads from other processes are untracked. Several cursors may be open on one tree at once, and
  point reads may run beside them: `get`, `get_chunks` and `range` take `&self`, and a cursor
  borrows the tree shared. A write, commit, rollback or `begin` takes `&mut` and so cannot run
  while a cursor is open (refused by the borrow checker). A read never reaps an expired writer or
  ends a read-only pin: the next `&mut` call does that.
- Freeing free pages in the middle of the data file. Only the run of free pages at the end of
  the file is returned, and a live page above a free page blocks the rest.
- A reader's snapshot has no cross-process write-skew protection beyond the safe-snapshot gate.
- SQL execution is partly built (M4 phase 3). The parser, binder, stored catalog, row layer,
  unique indexes, range cursor (several may be open at once), phantom tracking, the single-table
  executor, the session with transactions and savepoints, foreign keys and `CHECK` at statement
  end, and the sqllogictest gate (single-table scripts) are built, in `roomdb-sql`. The single-table
  SELECT supports `DISTINCT`, `OFFSET`, `IN`, `BETWEEN`, `CASE`, `CAST`, aggregates (`COUNT`, `SUM`,
  `AVG`, `MIN`, `MAX`, with `DISTINCT` inside the call), `GROUP BY` and `HAVING`. Not built: joins,
  planning and index selection, and streaming scans. The executor scans each table fully and reads
  it into memory, and it groups and sorts in memory. A grouped query outputs its groups in key order
  unless ORDER BY is given. A bound statement is valid only
  for the catalog it was bound against. A failed statement is rolled back to its start, so the
  transaction stays usable. The caller rolls back only to abandon a transaction, or after a doomed
  conflict. Uniqueness and primary keys are checked at statement end: UPDATE deletes the matched
  rows before it inserts the new ones, so `UPDATE s SET id = id + 1` succeeds, and a duplicate that
  survives the statement is refused.
- Raw keys written straight to the tree are not checked against the catalog's reserved byte `0xff`.
  The row layer checks every key it writes with `check_user_key`.
- Row layer limits: a table needs a PRIMARY KEY. TIMESTAMP and NULL-typed columns are refused with
  `Unsupported`, so a table with one cannot be read or written. A scan returns its whole result in
  memory. There are no savepoints in the row layer. The executor rolls a failed statement back to its start with a statement mark, so the caller rolls back only to abandon a transaction or after a doom. A key over
  `max_key_len` is refused by name, so long TEXT or BLOB values in a key column are refused. Foreign key and CHECK limits: NO ACTION and RESTRICT give the same result, both checked at
  statement end, so the standard's earlier check for RESTRICT is not built. SET DEFAULT is refused at
  CREATE TABLE. A CHECK nested deeper than 200 levels is refused at CREATE TABLE, so every stored
  expression decodes. Cascades that still change rows after 10,000 rounds fail with
  `CascadeTooDeep`. There is no ALTER TABLE, so constraints are set only at CREATE TABLE. A table
  that references itself can be dropped.
- UNIQUE with a NULL in the indexed values is not checked, so two rows with a NULL coexist. That
  is the SQL rule, not a gap. A unique check on a value with a NULL never refuses.
- The v2 wire protocol and the C API.
- Streaming is built on `BTree`, `Transaction`, `Snapshot`, `Database` and `ReadOnly` through
  `get_chunks`. The closure must not call back into the same database, which would deadlock on
  the lock it runs under. A test (`get_chunks_closure_that_calls_back_into_its_database_blocks_and_a_plain_one_completes`)
  shows that a re-entrant call hangs on all four handle types, on macOS only. A chain that ends early returns a
  shorter value without error, a known format limit (`a_truncated_chain_is_returned_short_as_a_known_limit`).
  A chain belongs to one stored version: purge frees the chains of versions it cuts, a rolled-back
  put frees the chain it wrote, and `check` counts every chain page as reachable or free.
- Continuous integration has never run. `.github/workflows/ci.yml` exists but is unverified until
  it runs on GitHub.
- Automated testing on Linux. The code compiles for Linux, but only macOS has been exercised.
- Loom or shuttle testing of latches. The facade uses one mutex and the tree has no latch code yet.

Read-only snapshots in other processes are refused with `Error::Conflict` while any read-write
transaction is open, so a long writer transaction starves them by design. A writer that exits
with a transaction open keeps the safe LSN at zero until the next open
(`reader_in_another_process_gets_no_snapshot_while_a_transaction_is_open`). Write skew across
processes cannot happen: only the lease holder runs read-write transactions, and a second
read-write process is refused with `Locked`. A reader in another process cannot be the
read side of a skew, because it gets no snapshot while a transaction is open.

Power loss with shared memory kept (`crash_keeping_shm` in `roomdb-sim`, used by half the
power-loss crashes) exposed a bug, now fixed. A rollback appends its records without a sync, and
the stable LSN was published at the log end, so after a power loss a read-only process could
take a snapshot past the durable log and fail with a checksum or past-end error. `publish_stable`
now calls `Engine::sync_log` first.

**Tested only in part:**

- Multi-process behaviour is tested with real processes (`crates/roomdb/tests/multiprocess.rs`),
  but power loss is covered only by the simulator. The bank test does not detect an unconditional
  safe-LSN store; the sequence test and the reader-gate test do. The bank reader runs until the
  writer exits, with a 120-second deadline as a guard against a hung writer. The sequence test
  keeps an attempt cap. The power-loss harness (`btree_tests.rs`, `power`) runs about 60 overflow-sized
  writes per crash mode across 40 seeds. Before recovery a read-only process either refuses to
  open (shared memory cleared) or may take a snapshot at the safe LSN the crash left. Those
  snapshots (43 in the mixed sweep) read the committed state, and none is taken while a
  transaction was open at the crash. Mutation checks on that sweep: removing the `sync_log` call
  before publishing fails four of the five power tests; the cross-process test
  `reader_in_another_process_gets_no_snapshot_while_a_transaction_is_open` fails when the writer
  stops withdrawing the safe LSN at open.
- The coordination region's memory ordering is not tested. The two-process test
  `snapshot_in_another_process_shows_whole_rounds_while_the_writer_holds_two_transactions_open`
  checks snapshot visibility and the open-transaction refusal, and it catches a safe LSN published
  while a transaction is open. It does not catch swapping the stable and safe stores, or relaxing
  every coordination atomic: both survive on arm64, and neither is tested on x86. No other process
  reads the stable word, so the store order has no cross-process consumer to test.
- The reader's expiry check is tested under real races in two processes, with a short
  transaction age: a snapshot read during expiry returns whole values or SnapshotTooOld. The
  post-read pin check is mutation-tested only weakly. Removing it is caught in 2 of 30 runs of the
  absent-key test, and never by the expiry test. A descent can return Corrupt("past the snapshot")
  during a real expiry race, and the post-read check is what maps it to SnapshotTooOld. A valid-pin
  case did exist: a snapshot could fail with `Corrupt` while its pin was valid. The writer now
  refuses such a pin (slice 34), and a deterministic test reproduces the schedule.
- A crash between the log copy and the control-file write is covered by a sweep: a failure is
  injected at every I/O of a checkpoint, for a workload that copies the log tail and one that
  trims free pages, with nine crash modes and both shared-memory outcomes. The sync-after-copy
  mutant fails 12 of 540 runs in the copy workload and 52 of 630 in the trimming workload, in six of
  the nine crash modes. The sweeps report every failing run. A
  deterministic Wal-level test (`a_log_copy_is_durable_when_its_call_returns`) also catches it.
  The Keep and Torn crash families share one schedule and seed, so they are correlated, not
  independent samples.
- The copy-cost rule for log truncation is distinguished by one test,
  `copy_rule_stops_a_slowly_moving_cut_from_recopying_the_tail`. The older bound test does not
  distinguish it.
- The proptest models cover serializable transactions (the interleaved and snapshot oracles),
  and snapshot and read-committed transactions (`weak_levels_oracle`, which has no serializable
  transactions in it). `mixed_levels_oracle` runs all three levels on the same keys. It does not
  predict dependency-cycle refusals, so it cannot catch a serializable transaction that records no
  read dependencies. The targeted test `write_skew_is_refused_when_serializable` does.
- The isolation checker (test-only: `history.rs`, `dep_graph.rs`, `txn_record.rs`, `workload.rs`)
  records interleaved histories at all three levels and checks them. Every read must return the
  newest value its view shows: a snapshot or serializable read is viewed at its begin, a
  read-committed read at its own step. Each level's dependency graph must avoid its forbidden
  cycles: none among serializable transactions; no write cycle and no single anti-dependency
  among snapshot transactions (write skew is allowed); no write cycle among read-committed ones.
  The proptests in `workload_tests.rs` run 3000 seeds per level with `PROPTEST_CASES=3000`, and
  all pass. The checker found a pruning bug in `ssi.rs`, now fixed and covered by
  `a_committed_pivot_is_found_after_an_unrelated_commit`. Mutation checks: disabling pivot refusal
  and disabling the first-committer check each fail the proptests. Snapshot visibility
  (`Engine::visible_to`) is checked by mutation: making a snapshot see every commit fails 28 storage
  tests, and dropping the reader's own writes fails 9. An off-by-one (`c <= lsn` in
  `committed_before`) survives every test, and it looks equivalent: a commit cannot sit at a
  reader's begin position. Histories across processes are not checked.
- The snapshot-start retry is tested by one storage test and one every-file multi-process test.
  Its argument that a copy into the file being read always changes the checkpoint field inside
  the window is untested. A single-attempt mutant fails the storage test but survives the
  multi-process test. `refresh_log`'s atomicity has no direct test. The create-path reset of the
  data-written word is untested, and the held-pin path in `pin_safe` is unchanged.
- The row layer (`roomdb-sql`): a model proptest over inserts, updates and deletes with commits,
  rollbacks and refused statements (`random_statements_match_a_model_and_rollbacks_leave_no_trace`),
  a crash test, snapshot and DROP tests, and UNIQUE at all three isolation levels (two open
  transactions, a transaction that begins before or after a commit, a crash). The model proptest
  covers a UNIQUE index on `v` next to the non-unique one on `k`. The prefix claim (a unique key
  without NULL is never a prefix of a key with one) is a proptest in `row_index_tests.rs`, and it
  passes. Mutation checks, each restored and compared with `cmp`: skipping the index removal on
  delete, skipping the NOT NULL check, skipping the primary-key duplicate check, skipping the unique
  check on insert, and skipping the row removal on DROP TABLE, each caught by at least one test.
  Also, with the UNIQUE work: removing the point read in insert (caught by 9 tests, including the
  committed-duplicate and begin-before-commit ones), putting the primary key back in the unique key
  (the gap returns: `two_open_transactions_cannot_both_insert_one_unique_value_at_any_level` and the
  serializable race tests fail), skipping the NULL-layout delete (caught by the unit test and the
  model proptest), and skipping the put when only the primary key changes under a unique value
  (caught by its unit test and the model proptest). Not checked: the own-row branch of `check_unique`
  by mutation. Multi-process row access is not tested.
- Constraints (`tests/foreign_keys.rs`, `tests/constraint_model.rs`, and the codec unit tests in
  `catalog_codec_tests.rs` and `catalog_expr_codec_tests.rs`): each action of NO ACTION, RESTRICT,
  CASCADE and SET NULL on delete and on update, a key that changes and comes back, a self
  reference, CHECK on NULL and on FALSE, the CREATE TABLE and DROP refusals, a failed cascade that
  leaves nothing written, crash and reopen, and a proptest model over a parent and a child for
  every pair of actions (200 cases, checked after every statement). Mutation checks, each restored
  and compared with `cmp`: skipping the foreign key check on a written row fails 7 tests, skipping
  the cascade child change fails 6, and treating a NULL CHECK result as failure fails 1. Not
  tested: RESTRICT against NO ACTION (they match, so no test separates them), two foreign keys from
  one table into the same parent in one statement, multi-process writes (the write lease makes the
  writer single), and the cost of the statement check on large tables.
- Undo: a write can leave undo one page over the threshold while it holds keys whose chains
  cannot be purged.
