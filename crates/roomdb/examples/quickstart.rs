//! A tour of the embedded API: create a database, run SQL, use a transaction and a connection,
//! and read the rows back. Run it with `cargo run -p roomdb --example quickstart`.

use roomdb::{Database, Options, OsVfs, Result, Vfs};

fn main() -> Result<()> {
    let vfs = OsVfs;
    let path = std::env::temp_dir()
        .join(format!("roomdb-quickstart-{}.roomdb", std::process::id()))
        .to_string_lossy()
        .into_owned();

    let db = Database::create(&vfs, &path, Options::default())?;

    // Each call to execute runs its statements; a script with one statement is autocommitted.
    db.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
        .expect("create table");
    db.execute("INSERT INTO people VALUES (1, 'Ada'), (2, 'Grace')")
        .expect("insert");

    // A transaction groups several calls; commit makes them durable.
    let tx = db.begin()?;
    tx.execute("INSERT INTO people VALUES (3, 'Edsger')")
        .expect("insert in transaction");
    tx.commit()?;

    // query runs exactly one SELECT and returns its rows.
    let rows = db
        .query("SELECT id, name FROM people ORDER BY id")
        .expect("select");
    println!("columns: {:?}", rows.columns());
    for row in rows.rows() {
        println!(
            "{:?} {:?}",
            row[0].as_integer().expect("integer id"),
            row[1].as_text().expect("text name"),
        );
    }

    // A connection keeps transaction control in SQL text: BEGIN, COMMIT, ROLLBACK, SAVEPOINT.
    let mut conn = db.connect();
    conn.execute("BEGIN; INSERT INTO people VALUES (4, 'Barbara'); ROLLBACK")
        .expect("rolled-back transaction");
    let count = db.query("SELECT id FROM people").expect("count");
    println!("rows after rollback: {}", count.rows().len());

    drop(conn);
    drop(db);
    for suffix in ["", "-wal", "-wal-b", "-ctl", "-lock", "-shm"] {
        vfs.remove(&format!("{path}{suffix}"))?;
    }
    Ok(())
}
