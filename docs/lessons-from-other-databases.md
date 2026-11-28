# Lessons from PostgreSQL, MySQL and Oracle

The biggest wins come from avoiding PostgreSQL's MVCC write amplification and wraparound, MySQL's loose isolation and lax typing, and Oracle's "snapshot too old" errors. These are proposals; the version-store change is already reflected in Transactions.

| Shortcoming | Seen in | What RoomDB does instead |
|---|---|---|
| Every update writes a full new tuple and touches every index (write amplification, table bloat, VACUUM tuning) | PostgreSQL | Secondary indexes store the primary key, not a physical address, so updates to non-key columns never touch them. **Decision**: newest version in place + undo-log version store (decided; see Transactions) |
| 32-bit transaction ids force freezing and risk wraparound shutdowns | PostgreSQL | 64-bit `TxnId` and `CommitTs`: no wraparound, no freeze pass |
| Long transactions silently bloat the version store until disk fills or reads fail ("snapshot too old") | PostgreSQL, MySQL, Oracle | Configurable max transaction age; oldest snapshot age and version-store size exposed as metrics; a reader is never failed while its snapshot is still live |
| `SERIALIZABLE` is really snapshot isolation and allows write skew | Oracle | True serializable via SSI, tested with the isolation checker |
| Default isolation mixes snapshot reads with current-read writes; gap locks cause surprise deadlocks | MySQL (InnoDB) | Writes and reads use the same snapshot; SSI tracks predicates without gap locks |
| DDL commits implicitly and cannot roll back | MySQL, Oracle | Catalog is ordinary MVCC tables, so DDL is fully transactional (already in plan) |
| Schema changes rewrite the table or take long exclusive locks; teams need gh-ost or pt-osc | PostgreSQL, MySQL | Schema version in each tuple header: `ADD COLUMN` / `DROP COLUMN` are metadata-only; index builds run online against a snapshot |
| Two logs (binlog + redo) need internal two-phase commit and extra fsyncs | MySQL | One WAL serves recovery, change data capture and future replication |
| Silent truncation, lax type coercion, `utf8` that is not real UTF-8 | MySQL | Strict typing always: overflow and bad casts are errors, not warnings; text is UTF-8 only |
| Empty string is treated as NULL | Oracle | `''` and `NULL` are distinct, per the SQL standard |
| Process per connection; needs an external pooler | PostgreSQL | Embedded first; the future server uses lightweight sessions on a thread pool |
| Major upgrades need a dump/restore or `pg_upgrade` | PostgreSQL | Versioned page and WAL formats; old pages are upgraded lazily on write |
| Plans change unexpectedly after statistics refresh, with no hints | PostgreSQL | `EXPLAIN ANALYZE` from day one; optional plan pinning later (Oracle-style baselines) |

These come from well-known behavior of each system, not from a fresh source check; version-specific details (for example newer MySQL defaults) should be verified before we cite them externally.
