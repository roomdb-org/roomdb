# Decisions and open questions

Nine design questions were settled on 2026-11-26. Later decisions are listed under Still open.

| Question | Decision |
|---|---|
| Deployment | v1 is an embedded library only. v2 adds a server with a RoomDB-native wire protocol (not PostgreSQL wire). |
| Public API | Rust only for v1. Public types stay handle-shaped so a C API can be added later. |
| Multi-process access | Several processes may open one database file. All of them read concurrently; one process at a time holds the write lease and may run many write transactions. See Multi-process access. |
| Default isolation | Serializable (SSI). Snapshot and read committed can be chosen per transaction. |
| Page size | Set at creation: a power of two from 4 to 64 KiB, stored in the file header, default 8 KiB. |
| Platforms | Linux (tier 1) and macOS for v1. Windows later, behind the `Vfs` trait. |
| Version storage | Newest version in place; older versions in a WAL-logged undo log. |
| Undo retention | Default max transaction age 10 minutes (older transactions abort); alert when undo passes 1 GiB. Both configurable. |
| SQL parser | `sqlparser-rs` (v0.64.0), pinned, with a custom RoomDB dialect. |
| TIMESTAMP (2026-11-28) | An i64 count of microseconds since 1970-01-01 00:00:00 UTC, proleptic Gregorian, years 0001 to 9999. No time zones, offsets or leap seconds. Keys use the i64 order-preserving encoding. Date conversion is hand-written. No timestamp arithmetic in v1. |
| Modulo (2026-11-28) | `%` takes INTEGER operands only and gives the truncated remainder, whose sign follows the dividend. Modulo by zero is a division-by-zero error. |
| BLOB casts (2026-11-28) | TEXT and BLOB convert both ways through UTF-8, and BLOB to TEXT fails on invalid UTF-8. BLOB with INTEGER, REAL or BOOLEAN is refused. |
| SET TRANSACTION (2026-11-28) | Supported before the first statement of an explicit transaction, overriding the BEGIN level. Refused after a statement and outside a transaction. |

**Still open**

- [ ] Decided 2026-11-27: readers in other processes use a WAL index (option 2), built in the storage layer. Built since: the reader and transaction age limit (default 10 minutes, stored in the header), log truncation by copy-forward, and read-only handles in the facade. Not built: serializability across isolation levels. Write skew across processes cannot happen: only the lease holder runs read-write transactions, and a reader in another process gets no snapshot while one is open (tested).
- [ ] v2 wire protocol scope: framing, pipelining, auth and TLS. To be designed after v1 ships.
