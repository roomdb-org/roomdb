# RoomDB: instructions for agents

RoomDB is an ACID-compliant transactional relational database written in Rust. Version 1 is an
embedded library. The main design doc is kept outside the repo. Two design notes live in `docs/`: `docs/reader-age-limit.md` and
`docs/log-truncation.md`.

## Decisions

These come from the design doc.

- **Deployment.** v1 is an embedded library only. v2 adds a server with a RoomDB-native wire
  protocol, not PostgreSQL's. Framing, pipelining, auth and TLS are designed after v1 ships.
- **Public API.** Rust only for v1. Public types stay handle-shaped so a C API can be added later.
- **Multi-process access.** Several processes may open one database file. All of them read
  concurrently. One process at a time holds the write lease and may run many write transactions.
- **Isolation.** Each read-write transaction picks serializable (SSI, the default), snapshot, or
  read committed. SSI covers transactions in one process. See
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
- **Range reads.** Range iteration belongs to the SQL executor, not to the storage milestones.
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
  `M<n> (slice N): summary`, with a body that says what changed and what is not tested. Number
  slices from the last commit in `git log`. End each message with
  `Co-Authored-By: Claude <noreply@anthropic.com>`.
- **Milestones.** Names used in commit messages: M1 is storage, M2 is the WAL and recovery, M3 is MVCC and concurrency, and M4 is SQL.
  Each slice is committed separately when asked.
- **Design doc.** When a decision changes, update the doc in the same pass. Progress, meaning what
  is built and what is not, is recorded in the design doc, not here.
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
