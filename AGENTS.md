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
- **Isolation.** The default is serializable (SSI). Snapshot and read committed can be chosen
  per transaction. SSI is built for transactions in one process. Read committed is not built.
- **Page size.** Set at creation, a power of two from 4 KiB to 64 KiB, stored in the file header.
  Default 8 KiB.
- **Platforms.** Linux is tier 1, and macOS is supported for v1. Windows comes later, behind the
  `Vfs` trait.
- **Version storage.** The newest version of a row is kept in place. Older versions go to an
  undo log that is logged in the WAL.
- **Undo retention.** The default maximum transaction age is 10 minutes, and older transactions
  abort. Undo growing past 1 GiB should raise an alert. Both limits are configurable.
- **SQL.** Parsing uses sqlparser-rs v0.64.0, pinned, with a custom RoomDB dialect.
- **Cross-process cache coherence.** Readers in other processes use a WAL-based snapshot path.
  The writer does not write dirty pages except at checkpoints, and a checkpoint waits for readers
  older than it. See `docs/reader-age-limit.md` and `docs/log-truncation.md`.
- **Reader and transaction age.** One per-database limit, stored in the header, default 10
  minutes. The writer expires readers and rolls back writer transactions older than it.

## Architecture

| Crate | Role |
|---|---|
| `crates/roomdb-common` | `Vfs` and `VfsFile` traits, `Error`, and the `Clock`, `Rng` and `Task` traits |
| `crates/roomdb-storage` | Pager, WAL, control file, engine, B+tree, coordination, and the OS backend (`os.rs`) |
| `crates/roomdb-sim` | Deterministic simulator: `SimVfs`, crash modes, `SplitMix64`, `SimClock` |
| `crates/roomdb` | Public facade: `Database`, `Transaction`, `Snapshot`, `ReadOnly`, `Options` |

Files for one database at `path`: `path` (data), `path-wal` and `path-wal-b` (two log files;
the active one is named by the control file), `path-ctl` (control file), `path-lock` (write
lease), `path-shm` (coordination region), and `path-slot-N` for N in 0..64 (one lock per open
process).

Mechanisms the code relies on:

- The WAL rule: a page is written only after its log records are durable.
- Frames are `len u32`, `crc32c u32`, payload. An LSN is the byte position in the log.
- Recovery is ARIES-style. Redo uses the page LSN. Full-page images are logged after each
  checkpoint so torn writes can be repaired.
- Undo is logical: restore the old value for a key. Compensation records mark finished undos.
- The control file has two alternating slots, each with a checksum.
- Locks are whole-file `flock`. The lease is `path-lock`, and each slot has its own file. The
  kernel frees a lock when its process dies.
- The coordination region holds the stable LSN, two horizons, and per-slot snapshot words, all
  as atomics.
- The data file changes only at checkpoints (no steal). A checkpoint writes nothing while a
  reader in another process is older than it.
- A checkpoint copies the live log tail into the inactive log file, then the control file names
  it. The copy costs no more than the span it cuts away. Log positions never change.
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
  deny it at the crate root. `unsafe` appears only in `crates/roomdb-storage/src/os.rs`, for
  `flock`, `mmap`, `munmap` and `clock_gettime`, each with a `SAFETY:` comment.
- **Determinism.** `clippy.toml` disallows `std::fs::File::open`, `File::create`,
  `remove_file`, `Instant::now`, `SystemTime::now`, `thread::spawn`, `thread::sleep`, and the
  `HashMap` and `HashSet` types. Use `BTreeMap` and `BTreeSet`. Only `os.rs` may touch the OS
  directly, and it carries a module-level `allow`.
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

**Built** (storage unless noted): pager with checksums; WAL with ARIES-style recovery; control
file; clustered B+tree with keys up to page/8 and inline values up to page/4; exclusive key locks for writes with no-wait conflicts; serializable snapshot isolation for
in-process transactions (`Error::Conflict` on refusal); tuple headers and an undo store; snapshot reads
that walk undo chains; purge; the write lease; the coordination region with per-slot liveness;
read-only handles that rebuild pages from the data file and the log; a no-steal data file
written at checkpoints; a reader and transaction age limit stored in the header (format version
2); log truncation by copy-forward; the commit table carried in checkpoint records; the facade
(`Database`, `Transaction`, `Snapshot`, `ReadOnly`).

**Not built:**

- Read committed isolation.
- Serializability for read-only transactions in other processes. The writer cannot see their
  reads, so the read-only anomaly is not refused for them.
- Predicate and range reads. The tree has only key reads, so phantoms are not tracked.
- The SQL layer, including the sqlparser-rs integration.
- The v2 wire protocol and the C API.
- Overflow pages. Values above page/4 are rejected.
- Vacuum beyond purge.
- The 1 GiB undo alert.
- A standing test for a crash during recovery.
- Automated testing on Linux. The code compiles for Linux, but only macOS has been exercised.
- Continuous integration. There is no CI configuration.

**Tested only in part:**

- Multi-process behaviour is simulated in one thread. The memory-ordering argument for the
  coordination region is reasoned, not exercised.
- The reader's expiry check between its first and last read has no test.
- A crash between the log copy and the control-file write is tested with injected failure.
- The copy-cost rule for log truncation is not distinguished by any test.
