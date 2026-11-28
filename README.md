# RoomDB

RoomDB is an embedded, single-node relational database written in Rust. It runs inside your
program, like SQLite, and gives full ACID transactions with serializable isolation by default.
Several processes can open the same database file: one writes at a time, and any number read.

RoomDB v1 is a library. You link it into your program, and there is no server.

## Status

- **Platforms:** Linux and macOS. Windows is not supported yet.
- **Not on crates.io.** Depend on it from Git (see below).
- **File format:** version 5. Database files written by older builds are refused on open, with no
  migration in v1.
- **Limits:**
  - A user key can be up to 1023 bytes with the default 8 KiB page size.
  - A database can hold at most 16,777,215 tables and indexes over its lifetime.
- **SQL:** a subset of SQL. Joins, aggregates, transactions and constraints work. The planner is
  basic: it uses primary-key and index ranges and simple pushdown. It is not a cost-based optimizer.

## Add it to your project

```toml
[dependencies]
roomdb = { git = "https://github.com/roomdb-org/roomdb" }
```

Database files conventionally end in `.roomdb`. The library accepts any path, so the extension is a convention, not a requirement.

## Quick start

The `quickstart` example in `crates/roomdb/examples` runs this code. Try it with:

```bash
cargo run -p roomdb --example quickstart
```

```rust
use roomdb::{Database, Options, OsVfs, Result, Vfs};

fn main() -> Result<()> {
    let vfs = OsVfs;
    let db = Database::create(&vfs, "app.roomdb", Options::default())?;

    db.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")?;
    db.execute("INSERT INTO people VALUES (1, 'Ada'), (2, 'Grace')")?;

    let rows = db.query("SELECT id, name FROM people ORDER BY id")?;
    println!("columns: {:?}", rows.columns());
    for row in rows.rows() {
        println!("{:?} {:?}", row[0].as_integer(), row[1].as_text());
    }
    Ok(())
}
```

Reopen a database with `Database::open(&vfs, path, Options::default())`. Open a read-only handle with
`Database::open_read_only`.

`Vfs` must be in scope to use the `OsVfs` methods, such as `remove`.

## Running SQL

- `db.execute(sql)` runs one or more statements, separated by `;`. A script with no explicit
  transaction runs as a single serializable transaction, and a failure rolls back the whole script.
  It returns one `Output` per data statement.
- `db.query(sql)` runs exactly one `SELECT` and returns a `ResultSet`.
- Read values with accessors: `as_integer()`, `as_real()`, `as_text()`, `as_blob()`,
  `as_boolean()` and `as_timestamp()`. `is_null()` tests for NULL.

## Transactions

```rust
let tx = db.begin()?;                       // serializable by default
tx.execute("INSERT INTO people VALUES (3, 'Edsger')")?;
let rows = tx.query("SELECT COUNT(*) FROM people")?;
tx.commit()?;                               // or tx.rollback()
```

Choose the isolation level with `db.begin_with(Isolation::Snapshot)`. The levels are
`Serializable`, `Snapshot` and `ReadCommitted`.

A write that conflicts with another open transaction fails at once with a conflict. Check it with
`is_conflict()` on the `SqlError`, or with `Error::Conflict` on the key-value API. The right response
is to roll back and retry.

## Transaction control in SQL text

`BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE` and `SET TRANSACTION` work in SQL text on a
connection:

```rust
let mut conn = db.connect();
conn.execute("BEGIN; INSERT INTO people VALUES (4, 'Barbara'); SAVEPOINT s; \
              INSERT INTO people VALUES (5, 'Lin'); ROLLBACK TO s; COMMIT")?;
```

The other handles (`Database`, `Transaction` and `Snapshot`) refuse these statements in SQL
text. Use `begin`, `commit` and `rollback` on them instead. A connection that is dropped with an open
transaction rolls it back.

## Snapshots and read-only handles

- `db.snapshot()` gives a consistent, read-only view of the data as it was when it was taken. Use it
  to run several reads against one state.
- `Database::open_read_only` opens a second handle from another process. It reads while a writer
  runs, and it can run `SELECT` only.

## Key-value API

Under the SQL layer there is a key-value API. Keys and values are byte slices.

```rust
db.put(b"session:42", b"alice")?;
assert_eq!(db.get(b"session:42")?, Some(b"alice".to_vec()));
db.delete(b"session:42")?;
```

Keys are kept apart from SQL data, so a key-value write cannot change a table's rows. A key-value
`get` can read back only the keys that key-value writes stored.

## Errors

- `roomdb::Error` covers the key-value API and storage, including `Conflict`.
- `roomdb::SqlError` covers SQL. Its `kind()` returns a `SqlErrorKind`, and `statement_index()` tells
  you which statement of a script failed.

## Building and testing

```bash
cargo test --workspace
```

The workspace uses a pinned Rust toolchain, so `rustup` installs it on the first `cargo` call.

The fuzz targets in `fuzz/` need nightly and `cargo-fuzz`. See `fuzz/README.md`.

## License

MIT. See [LICENSE](LICENSE).
