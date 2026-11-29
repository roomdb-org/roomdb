# Milestones

Five milestones, built bottom-up, each closed by a test gate. No dates yet; sizing is an open question.

Each gate is a test suite from the Testing section, so a milestone is done only when its ACID property is proven, not just implemented.

## M1 readiness

These choices are cheap in M1 and expensive later, because they fix the on-disk format or the shape of every page-touching function.

- [x] File header: magic, format version, page size, checksum type, little-endian throughout.
- [x] Page header: type, CRC32C, and a page LSN field reserved now (0 until M2).
- [ ] Tuple header: `xmin`, `xmax` and undo pointer reserved now, used from M3. Built in M3 steps 2 and 3, with a writer id and a tombstone flag in place of xmin and xmax.
- [x] Key encoding whose byte order matches sort order: integer sign, NULL position, UTF-8 byte order. Property-tested.
- [x] Maximum key size of page/8 (512 bytes at 4 KiB), not the quarter page first proposed. Values up to page/4 are inline; overflow chains are built: a value above page/4 goes to a chain, up to 16 MiB.
- [x] Every page change goes through one function (`Pager::write`); the flush path checks a durable-LSN gate, which is open until M2.
- [x] `Vfs` trait documents durability: what survives sync, directory sync on create and remove, macOS `F_FULLFSYNC`.
- [ ] Multi-process: the `Vfs` signatures for locks and shared mapping exist; implementations and multi-process simulation are M2.
- [x] B+tree deletes free only empty pages, with root collapse. No merging.
- [x] Public API is handle-shaped: `Database`, `Options`.

**Build order in M1**: workspace, CI and lints (including the ban on direct OS calls) → simulator traits and the simulated disk → pages and buffer pool → B+tree, tested against a reference model.

**M1 status (2026-11-26)**: the workspace builds and 17 tests pass, covering the simulator's crash semantics, a 200-case model test of the B+tree through syncs, crashes and reopens, a 30,000-key run, real-file round trips, and a bit-flip detection test. Clippy runs clean with warnings denied, and a deliberate bug in the search comparison makes the model tests fail, so they do catch errors.

Not yet: tuple headers (M3), file locks and shared mappings (M2), a CI configuration, and a run of the `F_FULLFSYNC` path on Linux (only macOS is exercised here).

**Correction**: M1's status note said file locks and shared mappings were M2 work. The roadmap puts the multi-process write lease in M3, and that is where they go. M2 covers the log and recovery only.

**M2 status (2026-11-26)**: the write-ahead log, checkpoints and crash recovery are built. The crash suite is the gate: a 300-case model test with random crashes (dropped, kept, or torn writes), plus targeted tests for undo after a checkpoint and for torn pages across 50 seeds. Committed data survives every crash in those runs, and uncommitted data never does. Two deliberate breaks, one disabling full-page images and one disabling undo, each fail the suite.

**Decisions made in M2**:

- Logging is physical: each record holds the changed byte range with its before and after bytes, not the physiological records the doc first proposed. It is simpler to undo and to make idempotent.
- A page's full image is logged before its first change after a checkpoint. That is what repairs a torn write during recovery.
- The checkpoint pointer lives in a separate control file with two alternating slots, not in the data file header. A torn write can damage only the slot being written.
- Transactions are single-writer for now. Concurrency and MVCC are M3.
- Commit flushes the log. The cache may hold uncommitted changes, and a checkpoint can write them out; recovery undoes them if they never commit.

**Not yet**: the log is never truncated, so recovery time grows with history. Group commit is absent, so each commit pays its own fsync. Recovery is not tested for a crash in the middle of recovery itself. Overflow pages, tuple headers, and file locks are still open.

**M3 status, first slice (2026-11-26)**: several transactions can be open at once, each identified by the LSN of its `Begin` record, so ids are unique. Key operations take an exclusive per-key lock. A conflicting access fails at once with a conflict error, so nothing waits and nothing deadlocks. Each key operation is logged as a logical record, and rollback and recovery undo it by running the inverse operation by key. Physical changes of a finished operation are skipped during undo, which keeps a rollback from disturbing a neighbouring transaction that shares the same page.

This is serializable for key operations, but it is not snapshot isolation yet. The gate for snapshot isolation is not claimed.

Checks: a three-transaction model test with conflicts, rollbacks, commits, checkpoints and crashes passes. Skipping logical undo fails four tests; disabling locks fails two.

**Remaining for M3**: tuple headers and an undo page store (the decided version store); snapshot reads and the commit-status low-water mark; the snapshot-isolation oracle; purge; the write lease, file locks and coordination file for multiple processes; a facade that allows several open transactions. Rolled-back splits leave extra nodes behind, since there is no merging. Crashes during recovery are not tested yet.

**M3 step 2: tuple header (2026-11-26)**: every stored value now starts with a 17-byte header: the writing transaction's id, a tombstone flag, and an undo pointer. The header is written on each put and checked on every read. Nothing reads the tombstone or undo pointer yet; they wait for the undo store and for MVCC deletes.

This closes the tuple-header readiness item, with one change from the original plan: the writer id takes the place of `xmin`, and the tombstone flag takes the place of `xmax`. The leaf-size argument holds: the largest entry is now 1557 bytes, below the 2039-byte limit for two entries on a 4 KiB page, and a test writes 60 largest-size entries to force splits.

Checks: header round-trip and malformed-input unit tests; a test that the writer is recorded on each write; a mutation that drops the writer id fails the test. Clippy is clean and all tests pass.

**M3 step 3: undo store (2026-11-26)**: superseded versions now go to undo pages in the data file, logged like any other page. Each undo page links to the previous one, so the consistency checker can walk them. A tuple's undo pointer names the version it replaced, and each undo record holds the full old tuple, so the chain of versions can be followed.

Two behaviour changes come with it. A delete now writes a tombstone version instead of removing the entry, so a key's history stays readable. Undoing a key operation restores the stored version exactly, header included, so a rolled-back delete brings back the original writer and pointer.

The file header gained the undo tail page and the bytes used on it. Purge is not built, so undo pages grow without bound for now.

A bug surfaced by the interleaved model: after an undo changed the file header, the engine kept its old copy in memory, and a later inverse operation put the free list on a live page. The fix reloads the header after undoing a page-0 change. A regression test replays the exact failing case; removing the fix makes it fail.

Checks: version-chain tests (update, delete, rollback, many undo pages across a crash). Clippy is clean and the workspace passes. Mutations caught: the writer id and the header reload.

Still to do in M3: snapshot reads, which use these chains; the snapshot-isolation gate; purge; the write lease and file locks; the multi-transaction facade.

**M3 step 4: snapshot reads (2026-11-26)**: a read-only snapshot transaction (begin_snapshot) reads the data committed before it began. It takes no key locks, so it never waits for or conflicts with a writer, and any write in it is rejected. Ordering uses the log: a transaction's snapshot is its Begin LSN, and a version is visible when its writer's Commit record comes earlier in the log, or the writer is the reader itself. Reads walk the undo chain until they reach a visible version.

The engine keeps a commit-status table, rebuilt from the whole log on open, so visibility survives a restart. Read-write transactions are unchanged: they keep exclusive key locks and read the latest committed value. Snapshot isolation is therefore claimed only for read-only snapshots, not for writers.

Checks: a snapshot oracle model with two writers and two snapshot readers, through commits, rollbacks, checkpoints and crashes. Each snapshot read must equal the committed state at the reader's begin, and readers never conflict. Mutations caught: ignoring commit order, and skipping the version walk.

Still to do in M3: purge (the commit table and undo area grow without it); the write lease and file locks; a facade that allows several open transactions and snapshots.

M3 step 5: purge (2026-11-27). Purge reclaims old versions. The horizon is the oldest open snapshot, or the log end if none is open. A version stays if it is the head or the newest version visible to an open snapshot; other versions are cut out and the rest are relinked. A tombstone everyone sees is removed with its history. Undo pages with no reachable record are freed. Keys locked by an open transaction are skipped. Purge runs as one transaction with nothing interleaved. The commit-status table is not pruned yet. The snapshot oracle now runs purge and checks every key for every open snapshot after each purge. Still to do in M3: pruning the commit table, the write lease and file locks, and the multi-transaction facade.

M3 step 6: commit table pruning (2026-11-27). Purge now freezes each version that every snapshot can see, writing a reserved writer id in place of the real one. After purge, the commit table forgets every writer that no reachable version refers to. Writers of keys still locked stay in the table, so the table is bounded by open transactions and the recent past. Reopening rebuilds the table from the whole log, so it grows again until the next purge. Tests show the table reaches zero after purge with no open transactions, locked writers stay, and purge after reopen trims it again. Mutations caught: forgetting every commit, and freezing regardless of visibility. Still to do in M3: the write lease and file locks, and the multi-transaction facade.

M3 step 7: write lease (2026-11-27). Opening a database, by create or open, first takes an exclusive lock on a separate lock file (path-lock) before touching the data, so recovery never runs beside another writer. A second open fails with Locked until the first handle closes. Locks are whole-file and non-blocking. The OS backend uses flock, which works on Linux and macOS and is released when the process dies. The simulator models handles as processes: a crash releases every lock, and dropping a handle releases its own. Checks: a second writer is refused until the first lets go; a crashed writer releases the lease; a refused open does not recover; two real handles conflict on macOS and release on close. Mutation caught: opening without the lease. Still to do: readers in other processes, which need cache coherence (an open question), the coordination file for cross-process snapshots, and the multi-transaction facade.

M3 step 8: facade (2026-11-27). A Database is now a shared handle: clones refer to one open database in the process, and several transactions and snapshots can be open at once. Each call locks the handle briefly. A conflicting key access fails at once with Conflict. Snapshot is a separate type with read methods only, so a write in a snapshot is rejected at compile time. Database get, put and delete still run in their own transactions. Checks: concurrent transactions conflict only on shared keys; a snapshot keeps its view while writers commit; clones share state and a second open is refused with Locked; purge is exposed. Mutation caught: a snapshot made as an ordinary transaction. Cost: each read through Database get writes a begin and a commit record; a read path that writes no records would remove that. With this, M3 is complete apart from readers in other processes, which waits on the cache-coherence question.

**M3 status, closing (2026-11-27).** M3 is built, except for the gaps listed below. Since step 8, the engine gained serializable snapshot isolation for transactions in one process, with pivot refusal (ssi.rs). Each transaction picks serializable, snapshot or read committed. Read-only handles in other processes take snapshots at the safe LSN, several per handle, and are refused with Conflict while a read-write transaction is open. A reader and transaction age limit is stored in the header, default 10 minutes. Undo raises an alert at 1 GiB and purges itself at 512 MiB. Log truncation works by copy-forward. Trailing free pages are returned at checkpoints that run with no transaction open in the process.

**M3 closed (2026-11-27).** M3 is closed with the known limits below. The gate was met by the isolation checker on 2026-11-27. Work after that gate, slices 18 to 36, added overflow streaming, a cross-process snapshot ordering test, crash-point sweeps through checkpoints, rebuilding of torn pages from the log, streaming on Database and ReadOnly, expiry race tests, a data-written word that refuses a pin the data file has passed, and a snapshot start that retries when the log moves.

**Known limits carried out of M3:**

- Memory ordering on the coordination region is not tested. The store-order and relaxed-atomics mutants survive on arm64, and x86 is untested. Closing this needs weakly ordered hardware runs, or loom and shuttle once there is latch code.
- The snapshot-start retry is tested in one scenario: a checkpoint pair inside a snapshot start overwrites the file being read, the start retries, and the snapshot is whole. Removing the retry, or allowing one attempt only, is killed by a_snapshot_start_retries_when_a_copy_overwrites_the_file_it_reads. The general claim that a copy into the file being read always changes the checkpoint field is not tested. Refresh atomicity has no direct test.
- The held-pin path in pin_safe and the create-path reset of the data-written word are tested. Killed mutants: the guard boundary, the guard disabled, the held branch storing the read word, the expired-pin arm in begin_reader_snapshot disabled, and clear_data_written removed from create. The held-pin guard is reachable only by setting the safe LSN below the pin directly.
- A truncated chain, one that ends early with a zero next pointer, returns a shorter value without error. Fixing it needs a length field, which is a format change. Decision pending.
- The Keep and Torn crash families share one schedule and seed, so their results are correlated, not independent.
- A streaming closure that calls back into its own database deadlocks. This is tested on macOS only.
- Histories that span processes are not checked by the isolation checker. The off-by-one mutant in the commit-position comparison is equivalent, and survives every test.
- Undo can run one page over the threshold while it holds keys whose chains cannot be purged.
- Vacuum for free pages in the middle of the file, and group commit from M2, are deferred.
- CI has never run, and Linux is untested.
- The root cargo test failure reported on 2026-11-27 has not been reproduced: four consecutive root runs passed. It is still open.
- The DST section describes a Scheduler, a Clock trait, seed replay, latency and bit-flip faults, and nightly CI. None of these is built. The section is pending a decision.
- Mixed-level serializability is a documented limit, kept on 2026-11-27.

**M3 not built.** Serializability across isolation levels: write skew between a serializable transaction and a snapshot or read-committed one is allowed. Write skew across processes cannot happen: only the lease holder runs read-write transactions, and a reader in another process gets no snapshot while one is open (tested). Range reads wait for M4 phase 2. Free pages in the middle of the file are not reclaimed. Loom and shuttle wait for latch code.

**Isolation checker (2026-11-27).** The M3 gate is met by a test-only checker. It records interleaved histories at all three levels, and each read is checked against the newest value its view shows. A snapshot or serializable read is viewed at its begin, and a read-committed read at its own step. Each level's dependency graph must avoid its forbidden cycles: none among serializable transactions, no write cycle and no single anti-dependency among snapshot transactions (write skew is allowed), and no write cycle among read-committed transactions. The random workloads pass 3000 seeds per level.

The checker found a real bug. When a transaction committed, SSI forgot any earlier commit that no running transaction overlapped, even if a committed transaction still did. The forgotten transaction could then hide a pivot, so a serializable reader could commit a stale read. The pruning now keeps a committed transaction while any tracked transaction overlaps it, and a directed test covers the case. Mutation checks: disabling pivot refusal and disabling the first-committer check each fail the proptests.

Snapshot visibility is checked by mutation: making a snapshot see every commit fails 28 storage tests, and dropping the reader's own writes fails 9. An off-by-one in the commit-position comparison survives every test, and it looks equivalent, since no commit can sit at a reader's begin position. Histories that span processes are not checked. The power-loss sweep found a bug, now fixed: a rollback published a stable LSN before syncing its log, so a read-only process started after a power loss could read past the durable log. Publishing now syncs first, and the sweep also runs with shared memory kept at the crash. A crash-point sweep covers every I/O of a truncating checkpoint, for two workloads, nine crash modes and both shared-memory outcomes.

**Overflow chains (2026-11-27).** A value above page/4 is written to a chain of overflow pages, and its leaf entry keeps the first page. The tuple header grew to 25 bytes to hold that pointer, and the file format is now version 4. A chain belongs to one stored version. Purge frees the chains of the versions it cuts, a rolled-back put frees the chain it wrote, and `check` counts every chain page as reachable or free. Values are capped at 16 MiB.

Tested: round trips at the inline boundary and across several pages, overwrites seen by a snapshot, rollbacks that reuse the freed pages, purge and delete, crashes with committed and uncommitted values, a read-only handle reading a writer's chain, and a model test over random sizes with commits, rollbacks, deletes and purges. Mutation checks: skipping the free on rollback, skipping the free in purge, and truncating chain reads each fail tests.

Tested: the power-loss harness writes overflow-sized values, about 60 per crash mode across 40 seeds, and streams them back. Streaming is built on BTree, Transaction, Snapshot, Database and ReadOnly through get_chunks. A chain that ends early returns short without error, a known format limit until values carry a length field.

**Decisions on 2026-11-27.** Keep no-wait conflicts, with no deadlock detection in v1. Keep the documented mixed-level limit. Build range reads with the SQL layer, in M4 phase 2. Remove the unused TransactionActive error. Reclaim space in the middle of the file later, with a vacuum command. Accept one page of undo overrun. Build overflow pages now and group commit later.

**M4 status (2026-11-28, after slice 41).** Phase 1, the parser in roomdb-sql, is built. Phase 2 is built: the binder, a transactional catalog stored in the data tree, and range iteration over the storage B+tree with serializable range reads and phantom tracking in the SSI tracker. Phase 3 is partly built:

- An executor for SELECT (one table, or INNER and LEFT joins as a nested-loop join), INSERT, UPDATE, DELETE, CREATE and DROP. Each statement is atomic and is rolled back to a mark when it fails.
- Row storage and secondary indexes. Unique index keys enforce uniqueness at every isolation level.
- Constraints checked at statement end: primary key, UNIQUE, NOT NULL, CHECK and foreign keys, with NO ACTION, RESTRICT, CASCADE, SET NULL and SET DEFAULT, plus constant column defaults.
- SELECT with WHERE, IN, BETWEEN, CASE, CAST, aggregates, GROUP BY, HAVING, DISTINCT, ORDER BY, OFFSET and LIMIT.
- A Session type with BEGIN (naming the isolation level), COMMIT, ROLLBACK and savepoints.
- A sqllogictest gate: thirteen suites, including joins, timestamp, modulo and BLOB casts, plus three negative suites that check the runner fails on a wrong result.

Not built in M4: nothing. Every M4 ticket is closed.

Built after slice 24, one git-bug ticket each:

- SET TRANSACTION ISOLATION LEVEL (c997979, slice 30). It is allowed before the first statement of an explicit transaction and fails after one. It is refused outside a transaction. See query-layer.md.
- CAST to and from BLOB (78a5ec7, slice 29). TEXT to BLOB gives UTF-8 bytes. BLOB to TEXT works only for valid UTF-8 and otherwise fails at run time. BLOB to BLOB is the identity. BLOB with INTEGER, REAL or BOOLEAN is refused by name.
- SQL through the roomdb facade (06e04dc, slice 26). Database, Transaction, Snapshot and ReadOnly each have execute and query, with SqlError. See query-layer.md, Facade.
- The % operator (e1a5559, slice 28). It takes INTEGER operands, and its result is the truncated remainder. Modulo by zero is a division-by-zero error. See query-layer.md.
- The TIMESTAMP type (cc95fc0, slice 27). It stores microseconds since the Unix epoch in UTC, for years 0001 to 9999, and casts to and from TEXT. It works in keys, indexes, comparison and literals. See query-layer.md.
- INNER and LEFT joins (80de53b, slice 25), as a nested-loop join. See query-layer.md, Joins.
- Column DEFAULT and the SET DEFAULT foreign key action (da6cb0b, slice 31). The catalog format is now version 4, and older catalogs are refused.
- Access-path selection (0a0740f, slice 33). SELECT, UPDATE and DELETE read only the primary key or index ranges that WHERE allows, for equality, range, BETWEEN, IN and IS NULL on constants. Serializable reads record only the ranges they read, so writes outside them no longer conflict. See query-layer.md, step 3.
- Constant folding and predicate pushdown (1ab5692, slice 35). Constants fold once per statement, and single-relation conjuncts filter join inputs when valid. Pushdown is refused for a WHERE conjunct on a LEFT-joined table, and for any statement whose WHERE or ON can fail. See query-layer.md, step 3.
- Fuzz targets for the parser, binder, page decoder and WAL reader (7db1f59, slices 32 and 36). Each target ran for 60 seconds with no crash after the fixes. Two bugs were fixed: a damaged WAL header overflowed during recovery, and deep FROM nesting overflowed the stack in debug builds (fcb67f8). Seeds are committed in fuzz/seeds, and generated corpus is ignored.
- Follow-up fixes (slices 37 to 41): key narrowing is gated on fallible predicates (2c62b8b), deep FROM nesting is refused before sqlparser (fcb67f8), frame lengths are checked before allocating in reads (486627f, 6f92cd1), and constant TIMESTAMP casts narrow again (1fd3f26).
- Key-value put and delete refuse keys that start with 0xff, returning Error::ReservedKey, through roomdb_sql::check_user_key (44a7a29, slice 43). Reads are not refused. A test shows a refused write leaves a SQL table unchanged.
- Opaque facade result types (08b1d8f, slice 44). Output, ResultSet, Value and DataType are facade types with accessors. Output, OutputKind and DataType are non_exhaustive. The roomdb-sql types are unchanged.
- Facade connection (e5ccfd1, slice 42). Database::connect returns a Connection that runs transaction control and savepoints in SQL text. Session state moved to SessionState in roomdb-sql, and the tree is passed per call. Tests in crates/roomdb/tests/connection.rs.
- A dropped Connection rolls back its open transaction (98fcc87, slice 45), as a dropped Transaction does. Tests in crates/roomdb/tests/connection.rs cover the released locks, invisible writes, and age expiry.
- Key-value keys are mapped under 0x01, so they cannot reach SQL rows (5a4dfcf, slice 46). The table and index id limit is lowered to 0x0100_0000, and the file format version is 5.

**Post-v1 (decided 2026-11-28).** The Scheduler trait for deterministic simulation (e8303fe) is deferred. Core crates do not spawn threads, and checkpoint and purge are explicit calls, so there are no background workers to schedule yet. The trait is added when background workers exist.

**Vacuum (M5 slice 4).** `BTree::vacuum` and `Database::vacuum` move the in-use pages at the end of the file into free holes below them, rewrite every reference to a moved page (header root and undo tail, internal child pointers, leaf and undo-record tuple headers, undo prev links and overflow next links), and cut the file to the pages in use. The moves commit as one transaction, and a checkpoint then cuts the file. A vacuum is refused with `Conflict` while a transaction is open in this process, or while a reader in another process is older than the log end. A reader older than the cut's checkpoint holds the cut back, and the cut happens at a later checkpoint. Tested: a model test over random writes with purge, a crash sweep over every operation of a vacuum with three crash modes, undo-chain and root movement, and the reader gates. Not tested: overflow and undo references under crash, multi-level trees under crash, and concurrent readers during the moves. Decision on 2026-11-28: vacuum is an explicit call, not automatic at checkpoints.
- Group commit (M5 slice 3, slice 5). Commits that wait together share one log sync. A commit is hidden from other transactions until its record is durable. See durability-and-recovery.md.

Memory ordering on the coordination region is checked by .github/scripts/memory-order-mutants.sh. It runs in .github/workflows/memory-order.yml on ubuntu-26.04 and ubuntu-26.04-arm: nightly on main, on manual dispatch, and on PRs that touch coord.rs, the coordination word trait, or the script and its allow-list. It is not part of the per-PR check run, because it is slow. The script mutates each of the 35 SeqCst sites in coord.rs to Relaxed. On macOS arm64 all 35 survive `cargo test -p roomdb-storage`, because that package's tests never run a second thread or process against Coord. Every survivor is allow-listed with that reason. The candidates to kill them are the threads and multiprocess tests in crates/roomdb/tests, which the script does not run. Closing this needs those tests run against the mutants on weakly ordered hardware, or loom or shuttle once there is latch code.
