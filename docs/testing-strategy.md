# Testing strategy

ACID claims are only as good as the crash and concurrency tests behind them, so fault injection is a first-class part of the build, not an afterthought.

| Layer | Technique | What it proves |
|---|---|---|
| Unit | `cargo test` per crate | Page layout, encoding, B+tree invariants |
| Property | `proptest` model tests vs an in-memory `BTreeMap` | B+tree and MVCC match a reference model |
| Concurrency | `loom` on latches and the lock manager (not built: the tree has no latch code yet) | No data races or lost wakeups |
| Crash | Deterministic simulator (below): drops unsynced writes, tears pages, injects I/O errors, replays from a seed | Atomicity and durability after crash + recovery |
| Isolation | Elle-style history checker over randomized concurrent workloads (built as a test-only checker for the M3 gate, over histories in one process; histories that span processes are not checked) | Claimed isolation level holds; no write skew under serializable |
| SQL correctness | `sqllogictest` suites in `crates/roomdb-sql/tests/slt`: nine suites for single-table SQL, plus three negative suites that check the runner fails on a wrong result. No join suites, since joins are not built | Query results match expectations |
| Fuzzing | `cargo-fuzz` on the parser, page decoder and WAL reader (not built yet) | No panics on corrupt or hostile input |

CI (.github/workflows/ci.yml) has never run. Once verified, it will run unit, property and `sqllogictest` on every push; crash and isolation suites run nightly with fixed seeds logged for replay.

## Deterministic simulation testing (DST)

RoomDB is built for DST from M1: every source of nondeterminism goes through a trait, so a whole run, including crashes, disk faults and thread interleavings, replays exactly from one 64-bit seed. This is the FoundationDB and TigerBeetle approach, and it finds the rare crash and concurrency bugs that ACID claims depend on.

| Nondeterminism | Production | Simulator |
|---|---|---|
| Disk I/O (`Vfs`) | `pread` / `pwrite` / `fsync` | In-memory disk that holds unsynced writes apart; can drop them, tear pages, flip bits, return EIO, add latency |
| Time (`Clock`) | OS monotonic clock | Virtual clock advanced by the simulator |
| Randomness (`Rng`) | OS-seeded | Derived from the run's seed |
| Concurrency (`Scheduler`) | OS threads for sessions and background workers (WAL flusher, checkpointer, purge) | One OS thread; the simulator picks which session or worker steps next |

**Design rules**

- Core crates never call `std::fs`, `std::time`, `std::thread` or `rand` directly; clippy `disallowed_methods` enforces it.
- Background workers are step functions (`fn step(&mut self) -> Progress`), driven by threads in production and by the simulator in tests.
- No `HashMap` iteration order in logic that affects results; use `BTreeMap` or a fixed hasher.
- Every run checks invariants: committed data survives crash and recovery, uncommitted data is never visible, and the history passes the isolation checker.
- A failing seed is the bug report: `ROOMDB_SEED=<n> cargo test -p roomdb-sim` reproduces it exactly.

**Tooling**: a small in-house simulator, since the core is synchronous and async-runtime simulators (madsim, turmoil) don't fit. Latch-level code inside the buffer pool and B+tree runs under real threads, so it stays covered by `loom` and `shuttle` instead.

CI runs a fixed seed set on every push and thousands of random seeds nightly; each roadmap gate is measured under the simulator.
