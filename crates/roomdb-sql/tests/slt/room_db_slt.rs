//! The RoomDB side of the sqllogictest gate: one database file per script, in a temporary
//! directory, driven through `roomdb_sql::parse` and `roomdb_sql::execute`.

use roomdb_sql::Output;
use roomdb_storage::BTree;
use roomdb_storage::os::OsVfs;
use roomdb_testutil::TempDir;
use sqllogictest::{DB, DBOutput, DefaultColumnType};

use crate::render::{column_types, render_row};
use crate::slt_error::{SltError, exec_failure, parse_failure};

const PAGE_SIZE: u32 = 8192;
const CACHE_PAGES: usize = 256;

/// A database for one script. The temporary directory lives as long as the database does.
pub struct RoomDbSlt {
    tree: BTree<OsVfs>,
    _dir: TempDir,
}

impl RoomDbSlt {
    /// Creates an empty database in a new temporary directory.
    pub fn open_fresh() -> Result<Self, SltError> {
        let dir = TempDir::new().map_err(SltError::harness)?;
        let path = dir.path().join("db");
        let path = path
            .to_str()
            .ok_or_else(|| SltError::harness("temporary path is not UTF-8"))?;
        let tree =
            BTree::create(&OsVfs, path, PAGE_SIZE, CACHE_PAGES).map_err(SltError::harness)?;
        Ok(Self { tree, _dir: dir })
    }
}

impl DB for RoomDbSlt {
    type Error = SltError;
    type ColumnType = DefaultColumnType;

    /// Runs one record's statement in its own transaction. The transaction commits when the
    /// statement succeeds. When it fails, the transaction is rolled back, so the next record starts
    /// clean.
    fn run(&mut self, sql: &str) -> Result<DBOutput<DefaultColumnType>, SltError> {
        let mut statements = roomdb_sql::parse(sql).map_err(|error| parse_failure(&error))?;
        if statements.len() != 1 {
            return Err(SltError::harness(format!(
                "a record holds one statement, found {}",
                statements.len()
            )));
        }
        let statement = statements.remove(0);

        let txn = self.tree.begin().map_err(SltError::harness)?;
        match roomdb_sql::execute(&mut self.tree, txn, &statement) {
            Ok(output) => {
                self.tree.commit(txn).map_err(SltError::harness)?;
                Ok(to_db_output(output))
            }
            Err(error) => {
                self.tree.rollback(txn).map_err(SltError::harness)?;
                Err(exec_failure(&error))
            }
        }
    }

    fn error_sql_state(error: &SltError) -> Option<String> {
        error.sqlstate().map(str::to_owned)
    }
}

fn to_db_output(output: Output) -> DBOutput<DefaultColumnType> {
    match output {
        Output::Rows(result) => DBOutput::Rows {
            types: column_types(&result.rows, result.columns.len()),
            rows: result.rows.iter().map(|row| render_row(row)).collect(),
        },
        Output::Affected(count) => DBOutput::StatementComplete(count),
        Output::Ddl => DBOutput::StatementComplete(0),
    }
}
