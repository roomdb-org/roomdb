# Query layer

v1 supports a pragmatic SQL subset, executed by a Volcano-style iterator pipeline. Vectorized execution can come later without changing the planner interface. As built, the executor is not a pipeline: each statement reads its rows into memory, then filters, groups, sorts and projects them in turn.

The M4 status in milestones.md lists what is built.

**SQL subset (v1)**

- DDL: `CREATE/DROP TABLE`, `CREATE/DROP INDEX`, constraints (PK, UNIQUE, NOT NULL, FK, CHECK), and column `DEFAULT <constant>`. Foreign key actions are NO ACTION, RESTRICT, CASCADE, SET NULL and SET DEFAULT.
- DML: `INSERT`, `UPDATE`, `DELETE`, `SELECT` with `WHERE`, `JOIN` (inner/left), `GROUP BY`, `ORDER BY`, `LIMIT`, aggregates.
- Transactions: `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE SAVEPOINT`, `SET TRANSACTION ISOLATION LEVEL`. REPEATABLE READ and READ UNCOMMITTED are refused by name.
- Types: `INTEGER` (i64), `REAL` (f64), `TEXT`, `BLOB`, `BOOLEAN`, `TIMESTAMP`, `NULL`.

**TIMESTAMP** (M4 slice 27). A TIMESTAMP is an i64 count of microseconds since 1970-01-01 00:00:00 UTC, for years 0001 to 9999, with no time zones.

- **Literals:** `TIMESTAMP 'YYYY-MM-DD[( |T)HH:MM:SS[.f{1,6}]]'` is checked at parse time and lowered to `CAST(text AS TIMESTAMP)`. `TIMESTAMP WITH TIME ZONE`, `DATE` and other typed literals are refused by name.
- **Casts:** TEXT and TIMESTAMP convert both ways, and bad text is a run-time cast error. The text form is `YYYY-MM-DD HH:MM:SS`, with `.ffffff` only when the fraction is not zero. TIMESTAMP with INTEGER, REAL or BOOLEAN is refused by name.
- **Columns:** a TIMESTAMP column refuses TEXT and INTEGER values, so use a literal or a CAST.
- **What works:** comparison (with TIMESTAMP only), ORDER BY, MIN, MAX, DISTINCT, GROUP BY, keys, UNIQUE, indexes, foreign keys and CHECK. SUM, AVG and arithmetic are refused.
- **Storage:** rows use tag `0x06` with 8 bytes big-endian, and keys use the INTEGER encoding of the microseconds.

**SET TRANSACTION** (M4 slice 30). `SET TRANSACTION ISOLATION LEVEL {SERIALIZABLE | SNAPSHOT | READ COMMITTED}` sets the level of the open explicit transaction. It is allowed only before the transaction's first statement, and it overrides a level named in BEGIN. When several are given, the last one wins. After any statement it fails with `SetTransactionTooLate`, even if that statement failed, and a SAVEPOINT counts as a statement. That error does not doom the transaction, which stays open at its level. Outside an explicit transaction it fails with `NoTransaction`, since RoomDB has no warnings. The session begins a new storage transaction at the new level and rolls back the one BEGIN started, which has done nothing. So the snapshot and the age-limit clock start at the SET TRANSACTION.

**Facade** (M4 slice 26, connection in slice 42). The public crate roomdb runs SQL through Database, Transaction, Snapshot and ReadOnly.

- `Database::execute` and `Transaction::execute` run each call in one transaction, and refuse transaction control in the text with `TransactionControl`.
- Transaction control in the text runs through a `Connection`, from `Database::connect`. A Connection holds the session state for one caller: the open transaction, its savepoints and its isolation level. It passes the shared storage tree to each call and locks it for that call only. BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE, ROLLBACK TO and SET TRANSACTION work as they do in roomdb_sql::Session.
- A Connection's execute returns one output per data statement. Control statements produce no output, so the outputs cannot be matched to statements by position. Statement indexes in errors count every statement.
- A dropped Connection rolls back its open transaction, as a dropped Transaction does. Its writes are discarded and its keys are released. A dropped Connection with no open transaction does nothing. The rollback's error is ignored, since drop cannot report it.
- `Snapshot` and `ReadOnly` run SELECT only. A write is refused with `SqlErrorKind::ReadOnly` before anything runs, and `ReadOnly` takes one snapshot per call, and fails with a retryable conflict while a writer transaction is open.
- `query(sql)` on each handle runs exactly one SELECT and returns its `ResultSet`.
- `SqlError::is_conflict` marks retryable conflicts. `statement_index` names the failed statement.

Known limits: a key-value write into the table and index id-prefix ranges is not refused (open ticket). A key that starts with `0xff` is refused with `Error::ReservedKey`.

- `Transaction::execute(sql)` runs a script in the caller's transaction, at its level. Each statement is atomic; the script as a whole is not, and stops at its first failure.
- `Database::execute(sql)` is autocommit. The script runs in one serializable transaction, and any failure rolls back the whole script, a refused commit included.
- `Snapshot` and `ReadOnly` run SELECT only. A script with any write is refused with `SqlErrorKind::ReadOnly` before any statement runs. `ReadOnly` takes one snapshot per call, and fails with a retryable conflict while a writer transaction is open.
- `query(sql)` on each handle runs exactly one SELECT and returns its `ResultSet`.
- Transaction control in SQL text (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, SET TRANSACTION) is refused with `SqlErrorKind::TransactionControl`. Use `begin_with`, `commit` and `rollback`. There is no `Connection` type yet, so SQL savepoints are not reachable through the facade.
- `SqlError::is_conflict` marks retryable conflicts. `statement_index` names the failed statement.

Known limits: `Output`, `ResultSet`, `Value` and `DataType` are facade types read through accessors, not roomdb-sql types. `Output`, `OutputKind` and `DataType` are `#[non_exhaustive]`, and `Output`, `ResultSet` and `Value` have private fields, so a new variant or column type does not break a match in user code. Key-value `put` and `delete` share one keyspace with SQL. A key that starts with `0xff` is refused with `Error::ReservedKey`, so key-value writes cannot reach the catalog. Table and index rows sit under 4-byte id prefixes that ordinary keys can also produce, so a key-value write can still reach a table's rows. That is not refused yet (see the open ticket on id-prefix collisions).

**Column DEFAULT and SET DEFAULT** (M4 slice 31).

- **Allowed defaults:** a default is a constant: a literal, NULL, a negative number, or a constant expression, folded once at CREATE TABLE. It must fit the column type as an INSERT value would, and INTEGER widens to REAL. A NOT NULL or PRIMARY KEY column cannot have DEFAULT NULL. A default that reads a column is refused by name, and so is one that fails to evaluate.
- **INSERT:** an INSERT gives each unnamed column its default, or NULL when it has none. `DEFAULT VALUES` and the `DEFAULT` keyword in VALUES stay refused.
- **SET DEFAULT:** ON DELETE and ON UPDATE SET DEFAULT set the referencing columns to their defaults, or NULL where there is none. The rows written are checked like any write (foreign key, CHECK, NOT NULL, UNIQUE). So a default that references a missing or just-deleted parent key fails the statement and rolls it back.

**Table nesting** (M4 slice 38). `parse()` refuses a statement whose FROM or JOIN parentheses nest more than ten levels with "statement is nested too deeply", before sqlparser runs. A parenthesis counts only where a table list takes a table: after FROM, JOIN or LATERAL, or after a comma or another counted parenthesis within a FROM list. Expression parentheses do not count. The limit keeps a debug build's stack well clear of the depth where sqlparser overflows (about 18 levels). Every table-list form is refused in v1 anyway (derived tables, parenthesized joins, comma-separated FROM lists), so the limit changes which error is reported, not which statements are accepted.

**Pipeline**

1. Parse: `sqlparser-rs` into an AST, using a custom RoomDB dialect and an exact pinned version, then lowered into RoomDB's own smaller AST so upstream breaking changes stay inside one module. Built as roomdb-sql (M4 slice 1), with identifiers folded to lowercase unless quoted. Refused by name: 1abc, 0x1F, 0o17, 0b101 and ORDER BY ALL. HAVING, DISTINCT, OFFSET, IN, BETWEEN, CASE and CAST are supported (M4 slice 17). CAST between TEXT and BLOB is supported (M4 slice 29). TEXT to BLOB gives the UTF-8 bytes, and BLOB to TEXT fails at run time on bytes that are not valid UTF-8. CAST between BLOB and INTEGER, REAL or BOOLEAN is refused by name, and so is CAST to NULL. The `%` operator is supported (M4 slice 28). It takes INTEGER operands only, and a REAL or other operand is a bind-time type error. The result is the truncated remainder, whose sign follows the dividend as in Rust, PostgreSQL and SQLite: 7 % -3 is 1, and -7 % 3 is -1. `x % 0` is a division-by-zero error, `i64::MIN % -1` is 0, and NULL in either operand gives NULL before the zero test. `%` in LIMIT and OFFSET expressions is still refused. LIKE and string aliases stay refused.
2. Bind: resolve names and types against the catalog. Built.
3. Plan: each base-table read picks an access path (`access_path.rs`), built in M4 slice 33. Conjuncts of WHERE of the forms `col = c`, `<`, `<=`, `>`, `>=`, BETWEEN, IN and IS NULL, with `c` a constant evaluated once, give key ranges on a primary key prefix or a secondary index prefix. A constant is used only when its key order equals SQL order: the same type, or an INTEGER for a REAL column. A REAL for an INTEGER column falls back to a scan. The choice, first match wins: the full primary key fixed by equality; then a fully fixed UNIQUE index with no NULL; then the longest equality prefix, primary key first and then indexes in creation order; then a bound on a first column; else a full scan. The base table and INNER-joined tables are narrowed, and an INNER-joined table also by its own ON conjuncts. A LEFT-joined table is narrowed only by its own ON conjuncts that refer to it alone. Narrowing of every table in a statement, and predicate pushdown, happen only when no WHERE or ON conjunct of the statement can fail (`can_fail.rs`). Otherwise every table is read in full, so a run-time error that a predicate raises on a row outside the ranges is raised, as in a full scan. Rows come back in primary key order, and the whole WHERE is still applied. A serializable read records only the ranges and rows it read, and a statement whose reads are refused records each whole table it reads. A TIMESTAMP constant is a CAST of its text. A constant CAST that evaluates without error is total, so a WHERE that compares a TIMESTAMP column with one narrows to the TIMESTAMP index. A constant CAST that fails keeps its error, and a CAST of a column is still refused. A serializable read records only the ranges and rows it read. Not built: a logical plan tree.
4. Execute: the access paths are the SeqScan and IndexScan of the design, but they are chosen per table read, not as pipeline operators. Joins are a NestedLoopJoin. HashJoin, Sort and HashAggregate are not built as separate operators.

**Constant folding and predicate pushdown** (M4 slice 35). Before a statement runs, each constant subexpression is evaluated once and replaced by its value. A constant that fails stays as written, so its error is raised where it was before. TIMESTAMP constants are not folded, since a literal has no TIMESTAMP form. They are evaluated per row, as before. A WHERE or ON conjunct that refers to one relation filters that relation's rows before the join, when that is valid: WHERE conjuncts on the base table and INNER-joined tables, and each joined table's own ON conjuncts. A WHERE conjunct on a LEFT-joined table is never pushed, since its NULL padding would change, and a LEFT join's left-side ON conjunct is never pushed, since it would drop padded rows. Nothing is pushed unless no conjunct of WHERE or ON can fail: arithmetic, unary minus and a CAST that changes type count as failing, unless the CAST is a constant that evaluates without error.

**Joins** (M4 slice 25). INNER and LEFT [OUTER] joins with ON run as a nested-loop join, and any number can appear in one query.

- **Order of evaluation:** joins apply left to right. Each ON sees the tables before it and the joined table.
- **Row shape:** a joined row is the base table's columns followed by each joined table's, in FROM order. LEFT pads an unmatched row with NULL. WHERE, grouping, aggregates, DISTINCT, ORDER BY, OFFSET and LIMIT then run on the joined rows.
- **Reads:** every table in FROM is scanned once through the transaction before any row is joined, even when no row reaches it. So a serializable transaction records a read of each.
- **Row order:** without ORDER BY, rows come in the base table's primary key order, then each joined table's.
- **Not supported:** RIGHT, FULL, CROSS, NATURAL and USING are refused by name, and UPDATE and DELETE take one table.
- **No HashJoin:** equality of key encodings is not SQL `=`. INTEGER 1 and REAL 1.0 can encode differently, and NULL never matches, so a hash join needs its own equality rule.

**Catalog**: system tables (`rdb_tables`, `rdb_columns`, `rdb_indexes`) stored as ordinary B+trees, so DDL is transactional too. As built, there are no separate system trees. Catalog rows live in the data tree under keys that start with the reserved byte `0xff`, with a tag byte for tables and indexes (`catalog_key.rs`). They are read and written through the transaction like any other key, so DDL is transactional, and a snapshot sees the catalog as it was when it began. Table rows and index entries are key ranges in the same tree, each under a 4-byte id prefix. Catalog rows are format version 4 since slice 31, which added column defaults. Rows of versions 1 to 3 are refused, so a database created before slice 31 does not open.
