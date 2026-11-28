//! Dispatch from a parsed statement to the binder for its kind.

use crate::ast::Statement;
use crate::bind_ddl::{bind_create_index, bind_create_table, bind_drop_index, bind_drop_table};
use crate::bind_dml::{bind_delete, bind_insert, bind_update};
use crate::bind_select::bind_select;
use crate::bound_statement::BoundStatement;
use crate::catalog::Catalog;
use crate::error::Result;

pub(crate) fn bind(statement: &Statement, catalog: &dyn Catalog) -> Result<BoundStatement> {
    Ok(match statement {
        Statement::CreateTable(create) => {
            BoundStatement::CreateTable(bind_create_table(create, catalog)?)
        }
        Statement::DropTable(drop) => BoundStatement::DropTable(bind_drop_table(drop, catalog)?),
        Statement::CreateIndex(create) => {
            BoundStatement::CreateIndex(bind_create_index(create, catalog)?)
        }
        Statement::DropIndex(drop) => BoundStatement::DropIndex(bind_drop_index(drop, catalog)?),
        Statement::Insert(insert) => BoundStatement::Insert(bind_insert(insert, catalog)?),
        Statement::Update(update) => BoundStatement::Update(bind_update(update, catalog)?),
        Statement::Delete(delete) => BoundStatement::Delete(bind_delete(delete, catalog)?),
        Statement::Select(select) => {
            BoundStatement::Select(Box::new(bind_select(select, catalog)?))
        }
        Statement::Begin { .. }
        | Statement::Commit
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::SetTransaction { .. } => BoundStatement::Control(statement.clone()),
    })
}
