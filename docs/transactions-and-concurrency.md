# Transactions and concurrency

RoomDB uses multi-version concurrency control (MVCC): readers never block writers, and each transaction reads from a consistent snapshot. Write-write conflicts are resolved first-updater-wins; the default serializable level adds SSI on top.

**Versioning**

- `A transaction's TxnId is the 64-bit LSN of its Begin record, so ids are unique and increase. Commit order is the LSN of its Commit record`.
- E`ach stored version has a 17-byte header: its writer's id, a tombstone flag and an undo pointer. The writer id replaced xmin, and the tombstone flag replaced xmax`. The newest version is updated in place; the prior version moves to an undo log (InnoDB/Oracle-style), reached through an undo pointer in the header. Undo records are WAL-logged, so rollback and crash undo both use them.
- A `read-only snapshot is the Begin LSN of its transaction. A version is visible when its writer's Commit record comes earlier in the log, or the writer is the reader itself`.
- A commit-status table (in-memory, persisted via WAL) maps `TxnId` to in-progress / committed(ts) / aborted.

**Isolation levels**

| Level | Mechanism | Anomalies prevented |
|---|---|---|
| Read committed | New snapshot per statement | Dirty reads |
| Snapshot | One snapshot per transaction + first-updater-wins | Dirty reads, non-repeatable reads, phantoms, lost updates |
| Serializable (default) | Snapshot + SSI read/write dependency tracking; abort on dangerous structure | All, among serializable transactions. Write skew with snapshot or read committed transactions is allowed. |

**Locking and deadlocks**

- `Writes take exclusive key locks. A write to a key that another open transaction holds fails at once with Conflict, and nothing waits`.
- Table-level intention locks guard DDL against concurrent DML.
- No deadlock detection in v1. Writes never wait, so no waits-for cycle can form. Callers retry on Conflict.

**Garbage collection**: purge removes undo records older than the oldest active snapshot. It runs as one transaction in the writer, and runs automatically once undo reaches 512 MiB. Table pages hold only the newest version, so they never bloat and there is no vacuum. Transactions older than 10 minutes abort by default, and an alert fires when undo passes 1 GiB.
