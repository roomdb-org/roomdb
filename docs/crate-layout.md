# Rust crate layout

A Cargo workspace with one crate per layer keeps dependencies one-directional and compile times low.

| Crate | Contents | Depends on |
|---|---|---|
| `roomdb-common` | Error types, `PageId`, `Lsn`, `TxnId`, value types, encoding | — |
| `roomdb-storage` | Disk manager, page layout, buffer pool, B+tree | common |
| `roomdb-wal` | Log writer, group commit, checkpoints, recovery | common, storage |
| `roomdb-txn` | Txn manager, MVCC visibility, lock manager, SSI, vacuum | common, storage, wal |
| `roomdb-sql` | Parser glue, binder, planner, executor, catalog | all of the above |
| `roomdb` | Public embedded API: `Database`, `Connection`, `Transaction`. As built (M4 slice 26): `Database`, `Transaction`, `Snapshot`, `ReadOnly` and `Options`, with SQL through `execute` and `query` on each handle, and `SqlError` and `SqlErrorKind`. `Connection` is not built | sql (as built: common, storage, sql) |
| `roomdb-cli` | Interactive shell | roomdb |

**Dependencies (proposed****; as built, the root Cargo.toml lists crc32c, libc, proptest, tempfile, thiserror and sqlparser****)**: `sqlparser` for parsing, `crc32c` for checksums, `parking_lot` for latches, `thiserror` for errors, `proptest` and `loom` for testing. No async runtime in the core; I/O is synchronous and goes through the Vfs, Clock, Rng and Scheduler traits in roomdb-common, with simulator implementations in a test-only roomdb-sim crate (see Testing).

**Unsafe policy**` as built: unsafe_code is denied workspace-wide. Unsafe appears only in roomdb-storage's os.rs`` and os_region.rs``, for flock, mmap, munmap and clock_gettime, each with a SAFETY comment. No Miri coverage yet`.
