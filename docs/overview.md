# Overview and goals

RoomDB is a single-node, embeddable relational database written in Rust that guarantees full ACID transactions with serializable isolation available. v1 runs in-process like SQLite on Linux and macOS, and several processes may share one database file; v2 adds a RoomDB-native wire protocol and server.

**ACID targets**

- **Atomicity**: a transaction's writes all commit or none do, including across a crash mid-commit.
- **Consistency**: primary key, unique, NOT NULL and foreign key constraints are checked before commit.
- **Isolation**: serializable by default via Serializable Snapshot Isolation (SSI) over MVCC; snapshot isolation and read committed available per transaction.
- **Durability**: a commit returns only after its WAL record is fsynced to disk.

**Non-goals for v1**

- Distributed transactions, replication or sharding.
- Full SQL standard coverage: window functions, CTE recursion and stored procedures wait.
- A cost-based optimizer beyond simple index selection.
