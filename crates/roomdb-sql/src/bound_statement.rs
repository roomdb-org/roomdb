use crate::ast::Statement;
use crate::bound_create_index::BoundCreateIndex;
use crate::bound_create_table::BoundCreateTable;
use crate::bound_delete::BoundDelete;
use crate::bound_drop_index::BoundDropIndex;
use crate::bound_drop_table::BoundDropTable;
use crate::bound_insert::BoundInsert;
use crate::bound_select::BoundSelect;
use crate::bound_update::BoundUpdate;

/// A statement after binding. Every name is resolved and every expression is typed.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundStatement {
    /// `CREATE TABLE`.
    CreateTable(BoundCreateTable),
    /// `DROP TABLE`.
    DropTable(BoundDropTable),
    /// `CREATE INDEX`.
    CreateIndex(BoundCreateIndex),
    /// `DROP INDEX`.
    DropIndex(BoundDropIndex),
    /// `INSERT`.
    Insert(BoundInsert),
    /// `UPDATE`.
    Update(BoundUpdate),
    /// `DELETE`.
    Delete(BoundDelete),
    /// `SELECT`. Boxed, because a bound SELECT is much larger than the other statements.
    Select(Box<BoundSelect>),
    /// `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE SAVEPOINT` or `SET TRANSACTION`. These
    /// name nothing in the catalog, so the parsed statement is carried unchanged.
    Control(Statement),
}
